pub mod catalog;
pub mod cert;
pub mod dns;
pub mod hosts;
pub mod log;
pub mod proxy;
pub mod proxy_bypass;
pub mod session;
pub mod tray;

pub fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: std::sync::OnceLock<std::sync::Arc<rustls::crypto::CryptoProvider>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(PROVIDER.get_or_init(|| {
        #[expect(
            deprecated,
            reason = "ring provider builds cleanly on MSVC without cmake/nasm; PQ KEX is not required here"
        )]
        std::sync::Arc::new(rustls::crypto::ring::default_provider())
    }))
}
