use bytes::Bytes;
use http::uri::{Authority, Scheme};
use http::{
    HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, Uri, Version, header,
};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Body as _;
use hyper::body::Incoming;
use hyper::client::conn::{http1 as client_h1, http2 as client_h2};
use hyper::server::conn::{http1 as server_h1, http2 as server_h2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};

use crate::catalog::{AccelerateRule, DomainMatcher, ProxyType, normalize_host};
use crate::cert::CaAuthority;
use crate::dns::DohResolver;
use crate::log;

pub type ProxyBody = BoxBody<Bytes, hyper::Error>;

const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_TLS_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const H1_FALLBACK_TTL: Duration = Duration::from_secs(300);
const H2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const H2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct NoCertVerify;

impl ServerCertVerifier for NoCertVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &crate::tls_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &crate::tls_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crate::tls_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct PoolKey {
    forward: String,
    port: u16,
    sni: String,
    ignore_ssl: bool,
}

type H2PoolEntry = (u64, client_h2::SendRequest<ProxyBody>);

#[derive(Clone)]
struct ProxyState {
    rules: Arc<Vec<AccelerateRule>>,
    matcher: Arc<DomainMatcher>,
    ca: Arc<CaAuthority>,
    resolver: Arc<DohResolver>,
    connector_verify_h2: TlsConnector,
    connector_insecure_h2: TlsConnector,
    connector_verify_h1: TlsConnector,
    connector_insecure_h1: TlsConnector,
    h2_pool: Arc<Mutex<HashMap<PoolKey, H2PoolEntry>>>,
    h1_fallback_until: Arc<Mutex<HashMap<PoolKey, Instant>>>,
    next_conn_id: Arc<AtomicU64>,
}

impl ProxyState {
    fn new(
        rules: Vec<AccelerateRule>,
        ca: Arc<CaAuthority>,
        resolver: Arc<DohResolver>,
        extra_roots: Option<RootCertStore>,
    ) -> Result<Self, String> {
        let roots = match extra_roots {
            Some(r) => r,
            None => {
                let mut r = RootCertStore::empty();
                r.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                r
            }
        };

        let provider = crate::tls_provider();
        let make_verify = |alpn: Vec<Vec<u8>>| -> Result<TlsConnector, String> {
            let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("配置上游 TLS 协议版本失败: {e}"))?
                .with_root_certificates(roots.clone())
                .with_no_client_auth();
            cfg.alpn_protocols = alpn;
            Ok(TlsConnector::from(Arc::new(cfg)))
        };

        let make_insecure = |alpn: Vec<Vec<u8>>| -> Result<TlsConnector, String> {
            let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("配置上游 TLS 协议版本失败: {e}"))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCertVerify))
                .with_no_client_auth();
            cfg.alpn_protocols = alpn;
            Ok(TlsConnector::from(Arc::new(cfg)))
        };

        let matcher = DomainMatcher::build(&rules);
        Ok(Self {
            rules: Arc::new(rules),
            matcher: Arc::new(matcher),
            ca,
            resolver,
            connector_verify_h2: make_verify(vec![b"h2".to_vec(), b"http/1.1".to_vec()])?,
            connector_insecure_h2: make_insecure(vec![b"h2".to_vec(), b"http/1.1".to_vec()])?,
            connector_verify_h1: make_verify(vec![b"http/1.1".to_vec()])?,
            connector_insecure_h1: make_insecure(vec![b"http/1.1".to_vec()])?,
            h2_pool: Arc::new(Mutex::new(HashMap::new())),
            h1_fallback_until: Arc::new(Mutex::new(HashMap::new())),
            next_conn_id: Arc::new(AtomicU64::new(1)),
        })
    }
}

pub struct ProxyServer {
    pub dual_stack: bool,
    pub https_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl ProxyServer {
    pub async fn start_default(
        rules: Vec<AccelerateRule>,
        ca: Arc<CaAuthority>,
        resolver: Arc<DohResolver>,
    ) -> Result<Self, String> {
        Self::start_with_ports(rules, ca, resolver, 443, Some(80), None, true).await
    }

    pub async fn start_with_ports(
        rules: Vec<AccelerateRule>,
        ca: Arc<CaAuthority>,
        resolver: Arc<DohResolver>,
        https_port: u16,
        http_port: Option<u16>,
        extra_roots: Option<RootCertStore>,
        try_dual_stack: bool,
    ) -> Result<Self, String> {
        let state = Arc::new(ProxyState::new(rules, ca, resolver, extra_roots)?);

        let (https_listener, dual_stack) = if try_dual_stack {
            match bind_dual_stack_tcp(https_port) {
                Ok(l) => (l, true),
                Err(e) => {
                    log::write(&format!(
                        "双栈监听 [::]:{https_port} 失败（{e}），回退到纯 IPv4 (0.0.0.0:{https_port})"
                    ));
                    (bind_ipv4_tcp(https_port)?, false)
                }
            }
        } else {
            (bind_ipv4_tcp(https_port)?, false)
        };

        let https_addr = https_listener
            .local_addr()
            .map_err(|e| format!("读取 HTTPS 监听地址失败: {e}"))?;

        let http_listener = match http_port {
            Some(port) => {
                let res = if dual_stack {
                    bind_dual_stack_tcp(port).or_else(|_| bind_ipv4_tcp(port))
                } else {
                    bind_ipv4_tcp(port)
                };
                match res {
                    Ok(l) => Some(l),
                    Err(e) => {
                        log::write(&format!("监听 HTTP :{port} 失败（将仅运行 HTTPS）: {e}"));
                        None
                    }
                }
            }
            None => None,
        };
        let http_addr = http_listener.as_ref().and_then(|l| l.local_addr().ok());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tasks = Vec::new();

        log::write(&format!(
            "反代监听已启动: HTTPS {https_addr}（{}）",
            if dual_stack {
                "IPv4/IPv6 双栈"
            } else {
                "仅 IPv4"
            }
        ));
        if let Some(addr) = http_addr {
            log::write(&format!("HTTP 重定向监听已启动: {addr}"));
        }

        tasks.push(tokio::spawn(accept_https_loop(
            https_listener,
            Arc::clone(&state),
            shutdown_rx.clone(),
        )));

        if let Some(listener) = http_listener {
            tasks.push(tokio::spawn(accept_http_redirect_loop(
                listener,
                https_addr.port(),
                shutdown_rx,
            )));
        }

        Ok(Self {
            dual_stack,
            https_addr,
            shutdown_tx,
            tasks,
        })
    }

    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        for task in self.tasks {
            tokio::select! {
                _ = task => {}
                _ = &mut deadline => {
                    break;
                }
            }
        }
    }
}

fn bind_dual_stack_tcp(port: u16) -> Result<TcpListener, String> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| format!("创建 IPv6 套接字失败: {e}"))?;
    socket
        .set_only_v6(false)
        .map_err(|e| format!("关闭 IPV6_V6ONLY 失败: {e}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞失败: {e}"))?;
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    socket
        .bind(&addr.into())
        .map_err(|e| format!("绑定 {addr} 失败: {e}"))?;
    socket
        .listen(1024)
        .map_err(|e| format!("监听 {addr} 失败: {e}"))?;
    TcpListener::from_std(socket.into()).map_err(|e| format!("转换为 Tokio TcpListener 失败: {e}"))
}

fn bind_ipv4_tcp(port: u16) -> Result<TcpListener, String> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| format!("创建 IPv4 套接字失败: {e}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞失败: {e}"))?;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    socket
        .bind(&addr.into())
        .map_err(|e| format!("绑定 {addr} 失败: {e}"))?;
    socket
        .listen(1024)
        .map_err(|e| format!("监听 {addr} 失败: {e}"))?;
    TcpListener::from_std(socket.into()).map_err(|e| format!("转换为 Tokio TcpListener 失败: {e}"))
}

async fn accept_https_loop(
    listener: TcpListener,
    state: Arc<ProxyState>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, peer)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(e) = handle_tls_connection(stream, state).await {
                                log::write_verbose(&format!("连接处理结束 ({peer}): {e}"));
                            }
                        });
                    }
                    Err(e) => {
                        log::write(&format!("accept HTTPS 连接失败: {e}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn accept_http_redirect_loop(
    listener: TcpListener,
    https_port: u16,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| async move {
                                let host = req
                                    .headers()
                                    .get(header::HOST)
                                    .and_then(|v| v.to_str().ok())
                                    .map(normalize_host)
                                    .unwrap_or_default();
                                if host.is_empty() {
                                    return Ok::<_, Infallible>(text_response(
                                        StatusCode::BAD_REQUEST,
                                        "missing Host header",
                                    ));
                                }
                                let pq = req
                                    .uri()
                                    .path_and_query()
                                    .map(|v| v.as_str())
                                    .unwrap_or("/");
                                let location = build_https_redirect_location(&host, https_port, pq);
                                let resp = Response::builder()
                                    .status(StatusCode::TEMPORARY_REDIRECT)
                                    .header(header::LOCATION, location)
                                    .body(empty_body())
                                    .unwrap_or_else(|_| {
                                        text_response(StatusCode::BAD_REQUEST, "bad location")
                                    });
                                Ok::<_, Infallible>(resp)
                            });
                            let _ = server_h1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                    Err(e) => {
                        log::write(&format!("accept HTTP 重定向连接失败: {e}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn handle_tls_connection(stream: TcpStream, state: Arc<ProxyState>) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let acceptor = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream);
    let start_handshake = tokio::time::timeout(Duration::from_secs(10), acceptor)
        .await
        .map_err(|_| "客户端 TLS Hello 超时".to_string())?
        .map_err(|e| format!("解析客户端 TLS Hello 失败: {e}"))?;

    let client_hello = start_handshake.client_hello();
    let sni = client_hello
        .server_name()
        .map(normalize_host)
        .ok_or_else(|| "客户端未提供 SNI".to_string())?;

    // Reject unaccelerated SNIs before generating or caching leaf certificates.
    if state.matcher.match_host(&sni).is_none() {
        return Err(format!("未匹配到加速规则 (SNI): {sni}"));
    }

    let server_cfg = state.ca.server_config_for_host(&sni)?;
    let tls_stream = tokio::time::timeout(
        Duration::from_secs(10),
        start_handshake.into_stream(server_cfg),
    )
    .await
    .map_err(|_| format!("客户端 TLS 握手超时 ({sni})"))?
    .map_err(|e| format!("客户端 TLS 握手失败 ({sni}): {e}"))?;

    let is_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
    let io = TokioIo::new(tls_stream);
    let default_sni = Arc::new(sni);

    let svc = service_fn(move |req: Request<Incoming>| {
        let state = Arc::clone(&state);
        let default_sni = Arc::clone(&default_sni);
        async move { Ok::<_, Infallible>(handle_request(req, state, &default_sni).await) }
    });

    if is_h2 {
        server_h2::Builder::new(TokioExecutor::new())
            .adaptive_window(true)
            .serve_connection(io, svc)
            .await
            .map_err(|e| format!("HTTP/2 连接错误: {}", format_error_chain(&e)))?;
    } else {
        server_h1::Builder::new()
            .serve_connection(io, svc)
            .with_upgrades()
            .await
            .map_err(|e| format!("HTTP/1.1 连接错误: {}", format_error_chain(&e)))?;
    }
    Ok(())
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ProxyState>,
    default_sni: &str,
) -> Response<ProxyBody> {
    let client_host = extract_request_host(&req, default_sni);
    let Some(rule_idx) = state.matcher.match_host(&client_host) else {
        log::write_verbose(&format!("未匹配到加速规则: {client_host}"));
        return text_response(
            StatusCode::MISDIRECTED_REQUEST,
            &format!("no rule matched host: {client_host}"),
        );
    };
    let rule = &state.rules[rule_idx];

    if is_websocket_upgrade(&req) && req.version() != Version::HTTP_2 {
        return match handle_websocket(req, &state, rule, &client_host).await {
            Ok(resp) => resp,
            Err(e) => {
                log::write_verbose(&format!("WebSocket 转发失败 ({client_host}): {e}"));
                text_response(StatusCode::BAD_GATEWAY, &e)
            }
        };
    }

    match forward_http(req, &state, rule, &client_host).await {
        Ok(resp) => resp,
        Err(e) => {
            log::write(&format!(
                "转发失败 ({client_host} [{}] -> {}): {e}",
                rule.name, rule.forward_domain
            ));
            text_response(StatusCode::BAD_GATEWAY, &e)
        }
    }
}

enum ForwardBody {
    Empty,
    Stream(Option<ProxyBody>),
}

impl ForwardBody {
    fn from_incoming(body: Incoming) -> Self {
        if body.size_hint().exact() == Some(0) {
            Self::Empty
        } else {
            Self::Stream(Some(body.boxed()))
        }
    }

    fn is_retryable(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn take(&mut self) -> Option<ProxyBody> {
        match self {
            Self::Empty => Some(empty_body()),
            Self::Stream(slot) => slot.take(),
        }
    }

    fn restore_if_stream(&mut self, body: ProxyBody) {
        if let Self::Stream(slot) = self {
            *slot = Some(body);
        }
    }
}

async fn forward_http(
    req: Request<Incoming>,
    state: &ProxyState,
    rule: &AccelerateRule,
    client_host: &str,
) -> Result<Response<ProxyBody>, String> {
    let upstream_sni = resolve_upstream_sni(rule, client_host);
    let upstream_host = resolve_upstream_host(rule, client_host);
    let pq = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/")
        .to_string();
    let method = req.method().clone();
    let mut headers = req.headers().clone();
    strip_hop_by_hop(&mut headers, false);
    let mut body = ForwardBody::from_incoming(req.into_body());

    let key = PoolKey {
        forward: rule.forward_domain.clone(),
        port: rule.port,
        sni: upstream_sni.clone(),
        ignore_ssl: rule.ignore_ssl,
    };

    let prefer_h2 = !is_h1_fallback_active(&state.h1_fallback_until, &key).await;

    // Step 1: Try pooled HTTP/2 connection when healthy and H2 is not in fallback cooldown.
    if prefer_h2 {
        let pooled = state.h2_pool.lock().await.get(&key).cloned();
        if let Some((conn_id, mut sender)) = pooled {
            if sender.is_closed() {
                remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
            } else {
                let ready = tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, sender.ready()).await;
                if matches!(ready, Ok(Ok(())))
                    && let Some(req_body) = body.take()
                {
                    let upstream_req = build_h2_request(
                        method.clone(),
                        &upstream_host,
                        &pq,
                        headers.clone(),
                        req_body,
                    )?;
                    match tokio::time::timeout(
                        UPSTREAM_REQUEST_TIMEOUT,
                        sender.try_send_request(upstream_req),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => return Ok(map_upstream_response(resp)),
                        Ok(Err(mut try_err)) => {
                            let chain = format_error_chain(try_err.error());
                            remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
                            log::write_verbose(&format!(
                                "复用 HTTP/2 连接失败 ({client_host}), 准备重连: {chain}"
                            ));
                            if let Some(unsent) = try_err.take_message() {
                                body.restore_if_stream(unsent.into_body());
                            } else if !body.is_retryable() {
                                return Err(format!("上游 HTTP/2 请求失败: {chain}"));
                            }
                        }
                        Err(_) => {
                            remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
                            if !body.is_retryable() {
                                return Err("上游 HTTP/2 请求超时".to_string());
                            }
                            log::write_verbose(&format!(
                                "复用 HTTP/2 请求超时 ({client_host}), 准备重连"
                            ));
                        }
                    }
                } else {
                    remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
                }
            }
        }
    }

    // Step 2: Dial a fresh connection (try H2 first unless in fallback cooldown).
    let tls = dial_upstream_tls(
        state,
        &rule.forward_domain,
        rule.port,
        &upstream_sni,
        rule.ignore_ssl,
        prefer_h2,
    )
    .await?;

    let negotiated_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
    let io = TokioIo::new(tls);

    if negotiated_h2 {
        let mut h2_builder = client_h2::Builder::new(TokioExecutor::new());
        h2_builder
            .timer(TokioTimer::new())
            .adaptive_window(true)
            .keep_alive_interval(H2_KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(H2_KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true);

        let (mut sender, conn) =
            tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, h2_builder.handshake(io))
                .await
                .map_err(|_| "上游 HTTP/2 握手超时".to_string())
                .and_then(|res| {
                    res.map_err(|e| format!("上游 HTTP/2 握手失败: {}", format_error_chain(&e)))
                })?;

        let conn_id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let pool = Arc::clone(&state.h2_pool);
        let key_clone = key.clone();
        let host_label = client_host.to_string();
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                log::write_verbose(&format!(
                    "上游 HTTP/2 连接结束 ({host_label}): {}",
                    format_error_chain(&e)
                ));
            }
            remove_h2_if_id(&pool, &key_clone, conn_id).await;
        });
        state
            .h2_pool
            .lock()
            .await
            .insert(key.clone(), (conn_id, sender.clone()));

        let req_body = body
            .take()
            .ok_or_else(|| "上游请求体已被消费".to_string())?;
        let upstream_req = build_h2_request(
            method.clone(),
            &upstream_host,
            &pq,
            headers.clone(),
            req_body,
        )?;
        match tokio::time::timeout(UPSTREAM_REQUEST_TIMEOUT, sender.send_request(upstream_req))
            .await
        {
            Ok(Ok(resp)) => return Ok(map_upstream_response(resp)),
            Ok(Err(e)) => {
                let chain = format_error_chain(&e);
                remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
                if !body.is_retryable() {
                    return Err(format!("上游 HTTP/2 请求失败: {chain}"));
                }
                // Fresh H2 connection failed — cache HTTP/1.1 fallback temporarily and retry via H1.
                log::write(&format!(
                    "上游 HTTP/2 异常 ({client_host} -> {}), 回退 HTTP/1.1 重试: {chain}",
                    rule.forward_domain
                ));
                mark_h1_fallback(&state.h1_fallback_until, key.clone()).await;
            }
            Err(_) => {
                remove_h2_if_id(&state.h2_pool, &key, conn_id).await;
                if !body.is_retryable() {
                    return Err("上游 HTTP/2 请求超时".to_string());
                }
                log::write(&format!(
                    "上游 HTTP/2 超时 ({client_host} -> {}), 回退 HTTP/1.1 重试",
                    rule.forward_domain
                ));
                mark_h1_fallback(&state.h1_fallback_until, key.clone()).await;
            }
        }

        // Step 3: HTTP/1.1 fallback retry for retryable requests after fresh H2 failure.
        let h1_tls = dial_upstream_tls(
            state,
            &rule.forward_domain,
            rule.port,
            &upstream_sni,
            rule.ignore_ssl,
            false,
        )
        .await?;
        let h1_io = TokioIo::new(h1_tls);
        return send_via_h1(h1_io, method, &upstream_host, &pq, headers, empty_body()).await;
    }

    let req_body = body
        .take()
        .ok_or_else(|| "上游请求体已被消费".to_string())?;
    send_via_h1(io, method, &upstream_host, &pq, headers, req_body).await
}

async fn send_via_h1(
    io: TokioIo<tokio_rustls::client::TlsStream<TcpStream>>,
    method: http::Method,
    upstream_host: &str,
    pq: &str,
    headers: HeaderMap,
    body: ProxyBody,
) -> Result<Response<ProxyBody>, String> {
    let (mut sender, conn) =
        tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, client_h1::handshake(io))
            .await
            .map_err(|_| "上游 HTTP/1.1 握手超时".to_string())
            .and_then(|res| {
                res.map_err(|e| format!("上游 HTTP/1.1 握手失败: {}", format_error_chain(&e)))
            })?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let upstream_req = build_h1_request(method, upstream_host, pq, headers, body)?;
    let resp = tokio::time::timeout(UPSTREAM_REQUEST_TIMEOUT, sender.send_request(upstream_req))
        .await
        .map_err(|_| "上游 HTTP/1.1 请求超时".to_string())
        .and_then(|res| {
            res.map_err(|e| format!("上游 HTTP/1.1 请求失败: {}", format_error_chain(&e)))
        })?;
    Ok(map_upstream_response(resp))
}

async fn handle_websocket(
    mut client_req: Request<Incoming>,
    state: &ProxyState,
    rule: &AccelerateRule,
    client_host: &str,
) -> Result<Response<ProxyBody>, String> {
    let upstream_sni = resolve_upstream_sni(rule, client_host);
    let upstream_host = resolve_upstream_host(rule, client_host);
    let pq = client_req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/")
        .to_string();

    let tls = dial_upstream_tls(
        state,
        &rule.forward_domain,
        rule.port,
        &upstream_sni,
        rule.ignore_ssl,
        false,
    )
    .await?;
    let io = TokioIo::new(tls);
    let (mut sender, conn) =
        tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, client_h1::handshake(io))
            .await
            .map_err(|_| "WebSocket 上游握手超时".to_string())?
            .map_err(|e| format!("WebSocket 上游握手失败: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    let mut headers = client_req.headers().clone();
    strip_hop_by_hop(&mut headers, true);
    coalesce_cookie_headers(&mut headers);
    let host_val = HeaderValue::from_str(&upstream_host)
        .map_err(|e| format!("上游 Host 头非法 ({upstream_host}): {e}"))?;
    headers.insert(header::HOST, host_val);

    let mut builder = Request::builder().method(client_req.method()).uri(&pq);
    if let Some(h) = builder.headers_mut() {
        *h = headers;
    }
    let upstream_req = builder
        .body(empty_body())
        .map_err(|e| format!("构造 WebSocket 上游请求失败: {e}"))?;

    let mut upstream_resp =
        tokio::time::timeout(UPSTREAM_REQUEST_TIMEOUT, sender.send_request(upstream_req))
            .await
            .map_err(|_| "WebSocket 升级响应超时".to_string())?
            .map_err(|e| format!("WebSocket 请求失败: {e}"))?;

    if upstream_resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Ok(map_upstream_response(upstream_resp));
    }

    let mut resp_builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    if let Some(h) = resp_builder.headers_mut() {
        *h = upstream_resp.headers().clone();
    }
    let client_resp = resp_builder
        .body(empty_body())
        .map_err(|e| format!("构造 101 响应失败: {e}"))?;

    let client_upgrade = hyper::upgrade::on(&mut client_req);
    let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
    tokio::spawn(async move {
        if let (Ok(client_io), Ok(upstream_io)) = (client_upgrade.await, upstream_upgrade.await) {
            let mut client_io = TokioIo::new(client_io);
            let mut upstream_io = TokioIo::new(upstream_io);
            let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await;
        }
    });

    Ok(client_resp)
}

async fn dial_upstream_tls(
    state: &ProxyState,
    forward: &str,
    port: u16,
    sni: &str,
    ignore_ssl: bool,
    allow_h2: bool,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let ips = state.resolver.resolve(forward).await?;
    let connector = match (ignore_ssl, allow_h2) {
        (true, true) => &state.connector_insecure_h2,
        (true, false) => &state.connector_insecure_h1,
        (false, true) => &state.connector_verify_h2,
        (false, false) => &state.connector_verify_h1,
    };

    let mut last_err = None;
    for ip in ips {
        let addr = SocketAddr::new(ip, port);
        let tcp =
            match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    stream
                }
                Ok(Err(e)) => {
                    last_err = Some(format!("连接 {addr} 失败: {e}"));
                    continue;
                }
                Err(_) => {
                    last_err = Some(format!("连接 {addr} 超时"));
                    continue;
                }
            };

        let server_name = ServerName::try_from(sni.to_string())
            .map_err(|e| format!("上游 SNI 非法 ({sni}): {e}"))?;
        match tokio::time::timeout(UPSTREAM_TLS_TIMEOUT, connector.connect(server_name, tcp)).await
        {
            Ok(Ok(tls)) => return Ok(tls),
            Ok(Err(e)) => {
                last_err = Some(format!("上游 TLS 握手失败 ({addr}, sni={sni}): {e}"));
            }
            Err(_) => {
                last_err = Some(format!("上游 TLS 握手超时 ({addr}, sni={sni})"));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| format!("无法连接到上游 {forward}:{port}")))
}

async fn remove_h2_if_id(pool: &Mutex<HashMap<PoolKey, H2PoolEntry>>, key: &PoolKey, conn_id: u64) {
    let mut guard = pool.lock().await;
    if guard.get(key).is_some_and(|(id, _)| *id == conn_id) {
        guard.remove(key);
    }
}

async fn is_h1_fallback_active(
    fallbacks: &Mutex<HashMap<PoolKey, Instant>>,
    key: &PoolKey,
) -> bool {
    let mut guard = fallbacks.lock().await;
    if let Some(&until) = guard.get(key) {
        if Instant::now() < until {
            return true;
        }
        guard.remove(key);
    }
    false
}

async fn mark_h1_fallback(fallbacks: &Mutex<HashMap<PoolKey, Instant>>, key: PoolKey) {
    let mut guard = fallbacks.lock().await;
    if guard.len() >= 512 {
        let now = Instant::now();
        guard.retain(|_, until| now < *until);
    }
    guard.insert(key, Instant::now() + H1_FALLBACK_TTL);
}

fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(source) = cur {
        let msg = source.to_string();
        if parts.last().is_none_or(|prev| prev != &msg) {
            parts.push(msg);
        }
        cur = source.source();
    }
    parts.join(" -> ")
}

pub fn build_https_redirect_location(host: &str, https_port: u16, path_and_query: &str) -> String {
    let formatted_host = if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if https_port == 443 {
        format!("https://{formatted_host}{path_and_query}")
    } else {
        format!("https://{formatted_host}:{https_port}{path_and_query}")
    }
}

pub fn resolve_upstream_sni(rule: &AccelerateRule, client_host: &str) -> String {
    match rule.fake_server_name.as_deref() {
        Some("@domain") => client_host.to_string(),
        Some(custom) if !custom.is_empty() => custom.to_string(),
        _ => {
            if rule.proxy_type == ProxyType::Redirect
                && rule.forward_domain.parse::<IpAddr>().is_err()
                && !rule.forward_domain.is_empty()
            {
                rule.forward_domain.clone()
            } else {
                client_host.to_string()
            }
        }
    }
}

pub fn resolve_upstream_host(rule: &AccelerateRule, client_host: &str) -> String {
    if rule.proxy_type == ProxyType::Redirect
        && rule.forward_domain.parse::<IpAddr>().is_err()
        && !rule.forward_domain.is_empty()
    {
        rule.forward_domain.clone()
    } else {
        client_host.to_string()
    }
}

fn build_h1_request(
    method: http::Method,
    upstream_host: &str,
    path_and_query: &str,
    mut headers: HeaderMap,
    body: ProxyBody,
) -> Result<Request<ProxyBody>, String> {
    coalesce_cookie_headers(&mut headers);
    let host_val = HeaderValue::from_str(upstream_host)
        .map_err(|e| format!("Host 头非法 ({upstream_host}): {e}"))?;
    headers.insert(header::HOST, host_val);
    let mut builder = Request::builder()
        .method(method)
        .uri(path_and_query)
        .version(Version::HTTP_11);
    if let Some(h) = builder.headers_mut() {
        *h = headers;
    }
    builder
        .body(body)
        .map_err(|e| format!("构造 HTTP/1.1 请求失败: {e}"))
}

/// Coalesce multiple HTTP/2 `cookie` header lines into a single RFC 6265 `Cookie` header for HTTP/1.1.
fn coalesce_cookie_headers(headers: &mut HeaderMap) {
    let cookies: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if cookies.len() <= 1 {
        return;
    }
    headers.remove(header::COOKIE);
    if let Ok(joined) = HeaderValue::from_str(&cookies.join("; ")) {
        headers.insert(header::COOKIE, joined);
    }
}

fn build_h2_request(
    method: http::Method,
    upstream_host: &str,
    path_and_query: &str,
    mut headers: HeaderMap,
    body: ProxyBody,
) -> Result<Request<ProxyBody>, String> {
    // In HTTP/2, `:authority` carries the host; omit duplicate `Host` header.
    headers.remove(header::HOST);
    let authority: Authority = upstream_host
        .parse()
        .map_err(|e| format!("Authority 非法 ({upstream_host}): {e}"))?;
    let uri = Uri::builder()
        .scheme(Scheme::HTTPS)
        .authority(authority)
        .path_and_query(path_and_query)
        .build()
        .map_err(|e| format!("构造 HTTP/2 URI 失败: {e}"))?;
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .version(Version::HTTP_2);
    if let Some(h) = builder.headers_mut() {
        *h = headers;
    }
    builder
        .body(body)
        .map_err(|e| format!("构造 HTTP/2 请求失败: {e}"))
}

fn map_upstream_response(resp: Response<Incoming>) -> Response<ProxyBody> {
    let status = resp.status();
    let mut headers = resp.headers().clone();
    strip_hop_by_hop(&mut headers, false);
    let body = resp.into_body().boxed();
    let mut builder = Response::builder().status(status);
    if let Some(h) = builder.headers_mut() {
        *h = headers;
    }
    builder
        .body(body)
        .unwrap_or_else(|_| text_response(StatusCode::BAD_GATEWAY, "invalid response headers"))
}

fn extract_request_host(req: &Request<Incoming>, default_sni: &str) -> String {
    // RFC 9113 §8.3.1: HTTP/2 prefers `:authority` (in URI) over `Host`.
    if req.version() == Version::HTTP_2
        && let Some(a) = req.uri().authority()
    {
        let normalized = normalize_host(a.as_str());
        if !normalized.is_empty() {
            return normalized;
        }
    }
    if let Some(h) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    {
        let normalized = normalize_host(h);
        if !normalized.is_empty() {
            return normalized;
        }
    }
    if let Some(a) = req.uri().authority() {
        let normalized = normalize_host(a.as_str());
        if !normalized.is_empty() {
            return normalized;
        }
    }
    default_sni.to_string()
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

fn strip_hop_by_hop(headers: &mut HeaderMap, preserve_websocket: bool) {
    let connection_tokens: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();

    for token in connection_tokens {
        if preserve_websocket && token == "upgrade" {
            continue;
        }
        if token == "host" || token == "content-length" {
            continue;
        }
        if let Ok(name) = HeaderName::from_bytes(token.as_bytes()) {
            headers.remove(name);
        }
    }

    let hop_headers = [
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
    ];
    for name in &hop_headers {
        headers.remove(name);
    }

    if !preserve_websocket {
        headers.remove(header::CONNECTION);
        headers.remove(header::UPGRADE);
    }
}

fn empty_body() -> ProxyBody {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed()
}

fn text_response(status: StatusCode, msg: &str) -> Response<ProxyBody> {
    let body = Full::new(Bytes::from(msg.to_string()))
        .map_err(|never| match never {})
        .boxed();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(body)
        .unwrap_or_else(|_| Response::new(empty_body()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::DohEndpoint;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn resolve_sni_and_host_semantics() {
        let local_at = AccelerateRule {
            name: "nexus".into(),
            port: 443,
            match_domains: vec!["nexusmods.com".into()],
            forward_domain: "cf.rmbgame.net".into(),
            ignore_ssl: true,
            fake_server_name: Some("@domain".into()),
            proxy_type: ProxyType::Local,
            listen_domains: vec![],
        };
        assert_eq!(
            resolve_upstream_sni(&local_at, "www.nexusmods.com"),
            "www.nexusmods.com"
        );
        assert_eq!(
            resolve_upstream_host(&local_at, "www.nexusmods.com"),
            "www.nexusmods.com"
        );

        let local_custom = AccelerateRule {
            name: "gh-raw".into(),
            port: 443,
            match_domains: vec!["*.githubusercontent.com".into()],
            forward_domain: "23.235.37.133".into(),
            ignore_ssl: true,
            fake_server_name: Some("Github".into()),
            proxy_type: ProxyType::Local,
            listen_domains: vec![],
        };
        assert_eq!(
            resolve_upstream_sni(&local_custom, "raw.githubusercontent.com"),
            "Github"
        );
        assert_eq!(
            resolve_upstream_host(&local_custom, "raw.githubusercontent.com"),
            "raw.githubusercontent.com"
        );
        assert!(ServerName::try_from("Github".to_string()).is_ok());

        let redirect_rule = AccelerateRule {
            name: "modio".into(),
            port: 443,
            match_domains: vec!["binary.lge.modcdn.io".into()],
            forward_domain: "binary.modcdn.io".into(),
            ignore_ssl: true,
            fake_server_name: None,
            proxy_type: ProxyType::Redirect,
            listen_domains: vec![],
        };
        assert_eq!(
            resolve_upstream_sni(&redirect_rule, "binary.lge.modcdn.io"),
            "binary.modcdn.io"
        );
        assert_eq!(
            resolve_upstream_host(&redirect_rule, "binary.lge.modcdn.io"),
            "binary.modcdn.io"
        );
    }

    #[test]
    fn strip_hop_by_hop_handles_websocket_flag() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("Upgrade, X-Secret-Hop"),
        );
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            HeaderName::from_static("x-secret-hop"),
            HeaderValue::from_static("1"),
        );
        headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("example.com"));

        let mut ws = headers.clone();
        strip_hop_by_hop(&mut ws, true);
        assert!(ws.contains_key(header::UPGRADE));
        assert!(ws.contains_key(header::CONNECTION));
        assert!(!ws.contains_key("x-secret-hop"));
        assert!(!ws.contains_key(header::TRANSFER_ENCODING));

        let mut normal = headers;
        strip_hop_by_hop(&mut normal, false);
        assert!(!normal.contains_key(header::UPGRADE));
        assert!(!normal.contains_key(header::CONNECTION));
        assert!(normal.contains_key(header::HOST));
    }

    #[test]
    fn redirect_location_brackets_ipv6_and_omits_default_port() {
        assert_eq!(
            build_https_redirect_location("store.steampowered.com", 443, "/app/10"),
            "https://store.steampowered.com/app/10"
        );
        assert_eq!(
            build_https_redirect_location("::1", 8443, "/ping"),
            "https://[::1]:8443/ping"
        );
    }

    #[test]
    fn cookie_headers_are_coalesced_for_http1() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("a=1"));
        headers.append(header::COOKIE, HeaderValue::from_static("b=2"));
        coalesce_cookie_headers(&mut headers);
        let values: Vec<&str> = headers
            .get_all(header::COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(values, vec!["a=1; b=2"]);
    }

    #[tokio::test]
    async fn end_to_end_https_h1_h2_custom_sni_and_websocket_proxy() {
        let _ = crate::tls_provider().as_ref().clone().install_default();

        // 1. Create a local CA (for proxy front-end) and an untrusted self-signed upstream CA (to verify ignoreSsl=true).
        let (proxy_ca, proxy_ca_der, _) =
            CaAuthority::generate_new_ca("WattLite Test Proxy CA").unwrap();
        let proxy_ca = Arc::new(proxy_ca);

        let (upstream_ca, upstream_ca_der, _) =
            CaAuthority::generate_new_ca("Untrusted Upstream CA").unwrap();

        // Spawn mock upstream HTTPS server supporting HTTP/1.1, HTTP/2, and WebSocket upgrade.
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let up_ca_arc = Arc::new(upstream_ca);
        let upstream_task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = upstream_listener.accept().await else {
                    break;
                };
                let up_ca = Arc::clone(&up_ca_arc);
                tokio::spawn(async move {
                    let acceptor =
                        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
                    let Ok(start) = acceptor.await else { return };
                    let sni = start
                        .client_hello()
                        .server_name()
                        .unwrap_or("unknown")
                        .to_string();
                    let cfg = up_ca.server_config_for_host(&sni).unwrap();
                    let Ok(tls) = start.into_stream(cfg).await else {
                        return;
                    };
                    let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                    let io = TokioIo::new(tls);
                    let sni_arc = Arc::new(sni);
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let sni_arc = Arc::clone(&sni_arc);
                        async move {
                            if is_websocket_upgrade(&req) {
                                let key = req
                                    .headers()
                                    .get("sec-websocket-key")
                                    .cloned()
                                    .unwrap_or_else(|| HeaderValue::from_static("test"));
                                let resp = Response::builder()
                                    .status(StatusCode::SWITCHING_PROTOCOLS)
                                    .header(header::UPGRADE, "websocket")
                                    .header(header::CONNECTION, "Upgrade")
                                    .header("sec-websocket-accept", key)
                                    .body(empty_body())
                                    .unwrap();
                                tokio::spawn(async move {
                                    if let Ok(upgraded) = hyper::upgrade::on(&mut req).await {
                                        let mut io = TokioIo::new(upgraded);
                                        let mut buf = [0u8; 64];
                                        if let Ok(n) = io.read(&mut buf).await {
                                            let _ = io.write_all(&buf[..n]).await;
                                        }
                                    }
                                });
                                return Ok::<_, Infallible>(resp);
                            }

                            let host = req
                                .headers()
                                .get(header::HOST)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string)
                                .or_else(|| req.uri().authority().map(|a| a.to_string()))
                                .unwrap_or_default();
                            let body_text = format!(
                                "sni={};host={};path={};ver={:?}",
                                sni_arc,
                                host,
                                req.uri().path(),
                                req.version()
                            );
                            Ok::<_, Infallible>(text_response(StatusCode::OK, &body_text))
                        }
                    });
                    if is_h2 {
                        let _ = server_h2::Builder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    } else {
                        let _ = server_h1::Builder::new()
                            .serve_connection(io, svc)
                            .with_upgrades()
                            .await;
                    }
                });
            }
        });

        let rules = vec![
            AccelerateRule {
                name: "local-sni".into(),
                port: upstream_port,
                match_domains: vec!["app.test.local".into()],
                forward_domain: "127.0.0.1".into(),
                ignore_ssl: true,
                fake_server_name: Some("custom-sni.local".into()),
                proxy_type: ProxyType::Local,
                listen_domains: vec![],
            },
            AccelerateRule {
                name: "verify-fail".into(),
                port: upstream_port,
                match_domains: vec!["strict.test.local".into()],
                forward_domain: "127.0.0.1".into(),
                ignore_ssl: false,
                fake_server_name: Some("strict.test.local".into()),
                proxy_type: ProxyType::Local,
                listen_domains: vec![],
            },
        ];

        // Start proxy on ephemeral IPv4 port with no external DoH needed (forward is 127.0.0.1).
        let resolver = Arc::new(DohResolver::new(DohEndpoint::default()).unwrap());
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(upstream_ca_der)).unwrap();
        let server = ProxyServer::start_with_ports(
            rules,
            Arc::clone(&proxy_ca),
            resolver,
            0,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let proxy_port = server.https_addr.port();

        // Client trusts proxy_ca.
        let mut client_roots = RootCertStore::empty();
        client_roots
            .add(CertificateDer::from(proxy_ca_der))
            .unwrap();

        // Test A: HTTP/2 through proxy with custom SNI and ignoreSsl=true.
        let mut h2_cfg = ClientConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(client_roots.clone())
            .with_no_client_auth();
        h2_cfg.alpn_protocols = vec![b"h2".to_vec()];
        let tcp = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let tls = TlsConnector::from(Arc::new(h2_cfg))
            .connect(
                ServerName::try_from("app.test.local".to_string()).unwrap(),
                tcp,
            )
            .await
            .unwrap();
        let (mut sender, conn) = client_h2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method("GET")
            .uri("https://app.test.local/hello")
            .body(empty_body())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            body.contains("sni=custom-sni.local"),
            "unexpected body: {body}"
        );
        assert!(
            body.contains("host=app.test.local"),
            "unexpected body: {body}"
        );
        assert!(body.contains("path=/hello"), "unexpected body: {body}");

        // Test B: Strict TLS rule (ignoreSsl=false) rejects untrusted upstream CA with 502.
        let strict_req = Request::builder()
            .method("GET")
            .uri("https://strict.test.local/check")
            .header(header::HOST, "strict.test.local")
            .body(empty_body())
            .unwrap();
        let mut h1_cfg = ClientConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(client_roots.clone())
            .with_no_client_auth();
        h1_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let h1_conn = TlsConnector::from(Arc::new(h1_cfg));

        let tcp2 = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let tls2 = h1_conn
            .connect(
                ServerName::try_from("strict.test.local".to_string()).unwrap(),
                tcp2,
            )
            .await
            .unwrap();
        let (mut s2, c2) = client_h1::handshake(TokioIo::new(tls2)).await.unwrap();
        tokio::spawn(async move {
            let _ = c2.await;
        });
        let resp2 = s2.send_request(strict_req).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::BAD_GATEWAY);

        // Test B2: With `extra_roots` trusting upstream_ca_der, ignoreSsl=false succeeds with 200 OK.
        let trusted_server = ProxyServer::start_with_ports(
            vec![AccelerateRule {
                name: "verify-ok".into(),
                port: upstream_port,
                match_domains: vec!["strict.test.local".into()],
                forward_domain: "127.0.0.1".into(),
                ignore_ssl: false,
                fake_server_name: Some("strict.test.local".into()),
                proxy_type: ProxyType::Local,
                listen_domains: vec![],
            }],
            Arc::clone(&proxy_ca),
            Arc::new(DohResolver::new(DohEndpoint::default()).unwrap()),
            0,
            None,
            Some(roots),
            false,
        )
        .await
        .unwrap();
        let tcp2b = TcpStream::connect(("127.0.0.1", trusted_server.https_addr.port()))
            .await
            .unwrap();
        let tls2b = h1_conn
            .connect(
                ServerName::try_from("strict.test.local".to_string()).unwrap(),
                tcp2b,
            )
            .await
            .unwrap();
        let (mut s2b, c2b) = client_h1::handshake(TokioIo::new(tls2b)).await.unwrap();
        tokio::spawn(async move {
            let _ = c2b.await;
        });
        let resp2b = s2b
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("/verified")
                    .header(header::HOST, "strict.test.local")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2b.status(), StatusCode::OK);
        trusted_server.stop().await;

        // Test C: WebSocket bidirectional upgrade through proxy.
        let tcp3 = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let tls3 = h1_conn
            .connect(
                ServerName::try_from("app.test.local".to_string()).unwrap(),
                tcp3,
            )
            .await
            .unwrap();
        let (mut s3, c3) = client_h1::handshake(TokioIo::new(tls3)).await.unwrap();
        tokio::spawn(async move {
            let _ = c3.with_upgrades().await;
        });
        let ws_req = Request::builder()
            .method("GET")
            .uri("/ws")
            .header(header::HOST, "app.test.local")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .body(empty_body())
            .unwrap();
        let mut ws_resp = s3.send_request(ws_req).await.unwrap();
        assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut ws_io = TokioIo::new(hyper::upgrade::on(&mut ws_resp).await.unwrap());
        ws_io.write_all(b"ping-wattlite").await.unwrap();
        let mut echo = [0u8; 13];
        ws_io.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"ping-wattlite");

        server.stop().await;
        upstream_task.abort();
    }

    #[tokio::test]
    async fn broken_upstream_h2_falls_back_to_http1_and_stale_h2_retries() {
        let _ = crate::tls_provider().as_ref().clone().install_default();
        let (proxy_ca, proxy_ca_der, _) =
            CaAuthority::generate_new_ca("Fallback Test Proxy CA").unwrap();
        let proxy_ca = Arc::new(proxy_ca);
        let (up_ca, _up_der, _) = CaAuthority::generate_new_ca("Fallback Test Up CA").unwrap();
        let up_ca = Arc::new(up_ca);

        // Case 1: Upstream negotiates ALPN h2, accepts TLS, then immediately drops TCP; H1 returns 200.
        let h2_broken_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let h2_broken_port = h2_broken_listener.local_addr().unwrap().port();
        let up_ca_1 = Arc::clone(&up_ca);
        let h2_broken_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2_broken_hits_srv = Arc::clone(&h2_broken_hits);
        let t1 = tokio::spawn(async move {
            while let Ok((tcp, _)) = h2_broken_listener.accept().await {
                let ca = Arc::clone(&up_ca_1);
                let hits = Arc::clone(&h2_broken_hits_srv);
                tokio::spawn(async move {
                    let acceptor =
                        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
                    let Ok(start) = acceptor.await else { return };
                    let sni = start
                        .client_hello()
                        .server_name()
                        .unwrap_or("up.local")
                        .to_string();
                    let cfg = ca.server_config_for_host(&sni).unwrap();
                    let Ok(mut tls) = start.into_stream(cfg).await else {
                        return;
                    };
                    if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let _ = tls.shutdown().await;
                        drop(tls);
                        return;
                    }
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(text_response(StatusCode::OK, "ok-via-h1"))
                    });
                    let _ = server_h1::Builder::new()
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });

        // Case 2: Upstream H2 accepts request #1, then closes socket before request #2 arrives.
        let h2_reset_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let h2_reset_port = h2_reset_listener.local_addr().unwrap().port();
        let up_ca_2 = Arc::clone(&up_ca);
        let h2_reset_conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2_reset_conns_srv = Arc::clone(&h2_reset_conns);
        let t2 = tokio::spawn(async move {
            while let Ok((tcp, _)) = h2_reset_listener.accept().await {
                let ca = Arc::clone(&up_ca_2);
                let conns = Arc::clone(&h2_reset_conns_srv);
                tokio::spawn(async move {
                    let acceptor =
                        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
                    let Ok(start) = acceptor.await else { return };
                    let sni = start
                        .client_hello()
                        .server_name()
                        .unwrap_or("up2.local")
                        .to_string();
                    let cfg = ca.server_config_for_host(&sni).unwrap();
                    let Ok(tls) = start.into_stream(cfg).await else {
                        return;
                    };
                    let conn_num = conns.fetch_add(1, Ordering::SeqCst);
                    let svc = service_fn(move |_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(text_response(StatusCode::OK, "ok-via-h2"))
                    });
                    if conn_num == 0 {
                        let fut = server_h2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(tls), svc);
                        let _ = tokio::time::timeout(Duration::from_millis(200), fut).await;
                    } else {
                        let _ = server_h2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(tls), svc)
                            .await;
                    }
                });
            }
        });

        let rules = vec![
            AccelerateRule {
                name: "broken-h2".into(),
                port: h2_broken_port,
                match_domains: vec!["broken-h2.test".into()],
                forward_domain: "127.0.0.1".into(),
                ignore_ssl: true,
                fake_server_name: None,
                proxy_type: ProxyType::Local,
                listen_domains: vec![],
            },
            AccelerateRule {
                name: "stale-h2".into(),
                port: h2_reset_port,
                match_domains: vec!["stale-h2.test".into()],
                forward_domain: "127.0.0.1".into(),
                ignore_ssl: true,
                fake_server_name: None,
                proxy_type: ProxyType::Local,
                listen_domains: vec![],
            },
        ];

        let server = ProxyServer::start_with_ports(
            rules,
            proxy_ca,
            Arc::new(DohResolver::new(DohEndpoint::default()).unwrap()),
            0,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let port = server.https_addr.port();

        let mut client_roots = RootCertStore::empty();
        client_roots
            .add(CertificateDer::from(proxy_ca_der))
            .unwrap();
        let mut h1_cfg = ClientConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(client_roots)
            .with_no_client_auth();
        h1_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let h1_conn = TlsConnector::from(Arc::new(h1_cfg));

        // Verify broken-H2 transparently falls back to HTTP/1.1 and caches fallback (hits == 1).
        for i in 0..2 {
            let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let tls = h1_conn
                .connect(
                    ServerName::try_from("broken-h2.test".to_string()).unwrap(),
                    tcp,
                )
                .await
                .unwrap();
            let (mut s, c) = client_h1::handshake(TokioIo::new(tls)).await.unwrap();
            tokio::spawn(async move {
                let _ = c.await;
            });
            let resp = s
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/fb-{i}"))
                        .header(header::HOST, "broken-h2.test")
                        .body(empty_body())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"ok-via-h1");
        }
        assert_eq!(
            h2_broken_hits.load(Ordering::SeqCst),
            1,
            "second request should reuse cached H1 fallback"
        );

        // Verify stale-H2 pool entry transparently reconnects and returns 200 OK.
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let tls = h1_conn
            .connect(
                ServerName::try_from("stale-h2.test".to_string()).unwrap(),
                tcp,
            )
            .await
            .unwrap();
        let (mut s, c) = client_h1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(async move {
            let _ = c.await;
        });
        let r1 = s
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("/s1")
                    .header(header::HOST, "stale-h2.test")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let _ = r1.into_body().collect().await.unwrap();

        tokio::time::sleep(Duration::from_millis(350)).await;

        let r2 = s
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("/s2")
                    .header(header::HOST, "stale-h2.test")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2 = r2.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&b2[..], b"ok-via-h2");

        server.stop().await;
        t1.abort();
        t2.abort();
    }
}
