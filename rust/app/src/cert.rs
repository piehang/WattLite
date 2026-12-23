use p12_keystore::{KeyStore, Pkcs12ImportPolicy, PrivateKey};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_ED25519,
    PKCS_RSA_SHA256, SanType,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::log;

const LEGACY_STORE_PACKAGE: &str = "4651ED44255E.47979655102CE_k6txddmbb6c52";
const MAX_LEAF_CACHE_ENTRIES: usize = 512;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct CaAuthority {
    issuer: Issuer<'static, KeyPair>,
    not_after: OffsetDateTime,
    leaf_cache: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

impl CaAuthority {
    pub fn load_or_create() -> Result<Self, String> {
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| "未找到 LOCALAPPDATA 环境变量".to_string())?;
        let target_dir = local_app_data
            .join("WattLite")
            .join("Data")
            .join("Plugins")
            .join("Accelerator");

        migrate_legacy_cert_if_needed(&local_app_data, &target_dir);

        let steamtools_pfx = target_dir.join("SteamTools.Certificate.pfx");
        if steamtools_pfx.is_file() {
            match Self::from_pfx_file(&steamtools_pfx, "") {
                Ok(ca) => {
                    log::write(&format!(
                        "已复用根证书: {} (到期: {})",
                        steamtools_pfx.display(),
                        ca.not_after.date()
                    ));
                    return Ok(ca);
                }
                Err(e) => {
                    log::write(&format!(
                        "已有 SteamTools 根证书不可用，将回退至 WattLite 独立根证书: {e}"
                    ));
                }
            }
        }

        let wattlite_pfx = target_dir.join("WattLite.Certificate.pfx");
        let wattlite_cer = target_dir.join("WattLite.Certificate.cer");
        if wattlite_pfx.is_file() {
            match Self::from_pfx_file(&wattlite_pfx, "") {
                Ok(ca) => {
                    log::write(&format!(
                        "已加载 WattLite 根证书: {} (到期: {})",
                        wattlite_pfx.display(),
                        ca.not_after.date()
                    ));
                    if wattlite_cer.is_file() {
                        ensure_root_cert_installed(&wattlite_cer);
                    }
                    return Ok(ca);
                }
                Err(e) => {
                    log::write(&format!("已有 WattLite 根证书不可用，重新生成: {e}"));
                }
            }
        }

        fs::create_dir_all(&target_dir)
            .map_err(|e| format!("创建证书目录失败 ({}): {e}", target_dir.display()))?;
        let (ca, cert_der, key_der) = Self::generate_new_ca("WattLite Root CA")?;
        save_ca_files(&wattlite_pfx, &wattlite_cer, &cert_der, &key_der)?;
        log::write(&format!(
            "已生成新 WattLite 根证书: {}",
            wattlite_cer.display()
        ));
        install_root_cert_best_effort(&wattlite_cer);
        Ok(ca)
    }

    pub fn from_pfx_file(path: &Path, password: &str) -> Result<Self, String> {
        let bytes =
            fs::read(path).map_err(|e| format!("读取证书文件失败 ({}): {e}", path.display()))?;
        Self::from_pfx_bytes(&bytes, password, path.display().to_string())
    }

    pub fn from_pfx_bytes(
        bytes: &[u8],
        password: &str,
        source_name: String,
    ) -> Result<Self, String> {
        let ks = KeyStore::from_pkcs12(bytes, password, Pkcs12ImportPolicy::Relaxed)
            .map_err(|e| format!("解析 PKCS#12 失败 ({source_name}): {e}"))?;
        let (_alias, chain) = ks
            .private_key_chain()
            .ok_or_else(|| format!("PKCS#12 中未找到私钥链 ({source_name})"))?;
        let leaf = chain
            .certs()
            .first()
            .ok_or_else(|| format!("PKCS#12 证书链为空 ({source_name})"))?;

        let cert_der_bytes = leaf.as_der().to_vec();
        let not_after = parse_and_validate_ca_expiry(&cert_der_bytes, &source_name)?;

        let key_der = PrivatePkcs8KeyDer::from(chain.key().as_der().to_vec());
        let key_pair = parse_ca_key_pair(&key_der)
            .map_err(|e| format!("解析 CA 私钥失败 ({source_name}): {e}"))?;
        let cert_der = CertificateDer::from(cert_der_bytes);
        let issuer = Issuer::from_ca_cert_der(&cert_der, key_pair)
            .map_err(|e| format!("构建 CA 签发器失败 ({source_name}): {e}"))?;

        Ok(Self {
            issuer,
            not_after,
            leaf_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn generate_new_ca(common_name: &str) -> Result<(Self, Vec<u8>, Vec<u8>), String> {
        let now = OffsetDateTime::now_utc();
        Self::generate_ca_with_window(
            common_name,
            now - TimeDuration::days(1),
            now + TimeDuration::days(3650),
        )
    }

    pub fn generate_ca_with_window(
        common_name: &str,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Result<(Self, Vec<u8>, Vec<u8>), String> {
        let key_pair = KeyPair::generate().map_err(|e| format!("生成 CA 密钥失败: {e}"))?;
        let mut params = CertificateParams::new(Vec::<String>::new())
            .map_err(|e| format!("创建 CA 参数失败: {e}"))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CountryName, "CN");
        dn.push(DnType::OrganizationName, "WattLite");
        dn.push(DnType::CommonName, common_name);
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params.not_before = not_before;
        params.not_after = not_after;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| format!("自签 CA 证书失败: {e}"))?;
        let cert_der = cert.der().to_vec();
        let key_der = key_pair.serialize_der();
        let issuer = Issuer::new(params, key_pair);

        Ok((
            Self {
                issuer,
                not_after,
                leaf_cache: Mutex::new(HashMap::new()),
            },
            cert_der,
            key_der,
        ))
    }

    pub fn not_after(&self) -> OffsetDateTime {
        self.not_after
    }

    pub fn server_config_for_host(&self, host: &str) -> Result<Arc<ServerConfig>, String> {
        let key = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if key.is_empty() {
            return Err("空 SNI 主机名".to_string());
        }

        if let Ok(cache) = self.leaf_cache.lock()
            && let Some(cfg) = cache.get(&key)
        {
            return Ok(Arc::clone(cfg));
        }

        let (leaf_der, leaf_key_der) = self.issue_leaf_cert(&key)?;
        let mut config = ServerConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("配置服务端 TLS 协议版本失败 ({key}): {e}"))?
            .with_no_client_auth()
            .with_single_cert(vec![leaf_der], PrivateKeyDer::Pkcs8(leaf_key_der))
            .map_err(|e| format!("构建服务端 TLS 配置失败 ({key}): {e}"))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let arc_cfg = Arc::new(config);

        if let Ok(mut cache) = self.leaf_cache.lock() {
            if cache.len() >= MAX_LEAF_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(key, Arc::clone(&arc_cfg));
        }
        Ok(arc_cfg)
    }

    pub fn issue_leaf_cert(
        &self,
        host: &str,
    ) -> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>), String> {
        let key_pair =
            KeyPair::generate().map_err(|e| format!("生成叶子密钥失败 ({host}): {e}"))?;
        let mut params = CertificateParams::new(Vec::<String>::new())
            .map_err(|e| format!("初始化叶子证书参数失败 ({host}): {e}"))?;

        let cn = truncate_cn(host);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.is_ca = IsCa::NoCa;
        // ECDSA leaf certificates use DigitalSignature only (RFC 5280 / RFC 8813).
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

        let san = if let Ok(ip) = host.parse::<IpAddr>() {
            SanType::IpAddress(ip)
        } else {
            let dns = host
                .to_string()
                .try_into()
                .map_err(|e| format!("非法 DNS SAN ({host}): {e}"))?;
            SanType::DnsName(dns)
        };
        params.subject_alt_names = vec![san];

        let now = OffsetDateTime::now_utc();
        let not_before = now - TimeDuration::days(1);
        let desired_after = now + TimeDuration::days(365);
        // Never issue a leaf certificate that outlives its issuing CA.
        let not_after = desired_after.min(self.not_after);
        if not_after <= now {
            return Err("CA 根证书已过期，无法签发叶子证书".to_string());
        }
        params.not_before = not_before;
        params.not_after = not_after;

        let cert = params
            .signed_by(&key_pair, &self.issuer)
            .map_err(|e| format!("签发叶子证书失败 ({host}): {e}"))?;

        Ok((
            CertificateDer::from(cert.der().to_vec()),
            PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
        ))
    }
}

fn truncate_cn(host: &str) -> &str {
    if host.len() <= 64 {
        return host;
    }
    let mut end = 64;
    while !host.is_char_boundary(end) {
        end -= 1;
    }
    &host[..end]
}

fn parse_and_validate_ca_expiry(
    cert_der: &[u8],
    source_name: &str,
) -> Result<OffsetDateTime, String> {
    let (_, x509) = x509_parser::parse_x509_certificate(cert_der)
        .map_err(|e| format!("解析 CA X.509 失败 ({source_name}): {e}"))?;
    let not_after_ts = x509.validity().not_after.timestamp();
    let not_after = OffsetDateTime::from_unix_timestamp(not_after_ts)
        .map_err(|e| format!("CA 有效期时间非法 ({source_name}): {e}"))?;
    let now = OffsetDateTime::now_utc();
    if not_after <= now {
        return Err(format!(
            "CA 证书已过期 ({source_name}, 到期={})",
            not_after.date()
        ));
    }
    Ok(not_after)
}

fn parse_ca_key_pair(key_der: &PrivatePkcs8KeyDer<'_>) -> Result<KeyPair, String> {
    let candidates = [
        &PKCS_RSA_SHA256,
        &PKCS_ECDSA_P256_SHA256,
        &PKCS_ECDSA_P384_SHA384,
        &PKCS_ED25519,
    ];
    let mut last_err = String::new();
    for alg in candidates {
        match KeyPair::from_pkcs8_der_and_sign_algo(key_der, alg) {
            Ok(kp) => return Ok(kp),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

fn migrate_legacy_cert_if_needed(local_app_data: &Path, target_dir: &Path) {
    let target_pfx = target_dir.join("SteamTools.Certificate.pfx");
    if target_pfx.is_file() {
        return;
    }

    let legacy_dir = local_app_data
        .join("Packages")
        .join(LEGACY_STORE_PACKAGE)
        .join("LocalState")
        .join("Plugins")
        .join("Accelerator");
    let legacy_pfx = legacy_dir.join("SteamTools.Certificate.pfx");
    if !legacy_pfx.is_file() {
        return;
    }

    if let Err(e) = fs::create_dir_all(target_dir) {
        log::write(&format!("迁移历史证书创建目录失败: {e}"));
        return;
    }

    if let Err(e) = fs::copy(&legacy_pfx, &target_pfx) {
        log::write(&format!("迁移历史证书失败: {e}"));
        return;
    }

    let legacy_cer = legacy_dir.join("SteamTools.Certificate.cer");
    let target_cer = target_dir.join("SteamTools.Certificate.cer");
    if legacy_cer.is_file() && !target_cer.is_file() {
        let _ = fs::copy(&legacy_cer, &target_cer);
    }
    log::write(&format!(
        "已迁移已有根证书到独立数据目录: {}",
        target_dir.display()
    ));
}

fn save_ca_files(
    pfx_path: &Path,
    cer_path: &Path,
    cert_der: &[u8],
    key_der: &[u8],
) -> Result<(), String> {
    let mut ks = KeyStore::new();
    let cert = p12_keystore::Certificate::from_der(cert_der)
        .map_err(|e| format!("封装根证书失败: {e}"))?;
    let private_key =
        PrivateKey::from_der(key_der).map_err(|e| format!("封装 CA 私钥失败: {e}"))?;
    let chain = p12_keystore::PrivateKeyChain::new("wattlite", private_key, vec![cert]);
    ks.add_entry(
        "wattlite",
        p12_keystore::KeyStoreEntry::PrivateKeyChain(chain),
    );
    let pfx_bytes = ks
        .writer("")
        .write()
        .map_err(|e| format!("序列化 PKCS#12 失败: {e}"))?;

    write_file_atomic(cer_path, cert_der)
        .map_err(|e| format!("保存根证书 .cer 失败 ({}): {e}", cer_path.display()))?;
    write_file_atomic(pfx_path, &pfx_bytes)
        .map_err(|e| format!("保存根证书 .pfx 失败 ({}): {e}", pfx_path.display()))?;
    Ok(())
}

fn write_file_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn ensure_root_cert_installed(cer_path: &Path) {
    let check = Command::new("certutil")
        .args(["-verifystore", "Root", "WattLite Root CA"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    if matches!(check, Ok(s) if s.success()) {
        return;
    }
    install_root_cert_best_effort(cer_path);
}

fn install_root_cert_best_effort(cer_path: &Path) {
    let output = Command::new("certutil")
        .args(["-addstore", "Root"])
        .arg(cer_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(o) if o.status.success() => {
            log::write("已将 WattLite 根证书安装至受信任根证书颁发机构");
        }
        Ok(o) => {
            let err_text = String::from_utf8_lossy(&o.stderr);
            log::write(&format!(
                "certutil 安装根证书返回非零状态 ({}): {}",
                o.status,
                err_text.trim()
            ));
        }
        Err(e) => log::write(&format!("调用 certutil 安装根证书失败: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_save_reload_ca_and_issue_leaf() {
        let dir = std::env::temp_dir().join(format!("wattlite_cert_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pfx = dir.join("test.pfx");
        let cer = dir.join("test.cer");

        let (_ca, cert_der, key_der) = CaAuthority::generate_new_ca("WattLite Test CA").unwrap();
        save_ca_files(&pfx, &cer, &cert_der, &key_der).unwrap();

        let reloaded = CaAuthority::from_pfx_file(&pfx, "").unwrap();
        let cfg1 = reloaded
            .server_config_for_host("store.steampowered.com")
            .unwrap();
        let cfg2 = reloaded
            .server_config_for_host("STORE.STEAMPOWERED.COM.")
            .unwrap();
        assert!(Arc::ptr_eq(&cfg1, &cfg2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaf_validity_is_capped_to_ca_and_expired_ca_is_rejected() {
        let now = OffsetDateTime::now_utc();
        let short_after = now + TimeDuration::days(30);
        let (ca, _der, _key) = CaAuthority::generate_ca_with_window(
            "Short CA",
            now - TimeDuration::days(1),
            short_after,
        )
        .unwrap();
        let (leaf_der, _) = ca.issue_leaf_cert("example.com").unwrap();
        let (_, x509) = x509_parser::parse_x509_certificate(&leaf_der).unwrap();
        assert!(x509.validity().not_after.timestamp() <= short_after.unix_timestamp());

        let (_exp_ca, exp_der, exp_key) = CaAuthority::generate_ca_with_window(
            "Expired CA",
            now - TimeDuration::days(10),
            now - TimeDuration::days(1),
        )
        .unwrap();
        let dir =
            std::env::temp_dir().join(format!("wattlite_exp_cert_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pfx = dir.join("expired.pfx");
        let cer = dir.join("expired.cer");
        save_ca_files(&pfx, &cer, &exp_der, &exp_key).unwrap();
        assert!(CaAuthority::from_pfx_file(&pfx, "").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local SteamTools.Certificate.pfx in %LOCALAPPDATA%"]
    fn load_local_steamtools_pfx_and_issue_leaf() {
        let _ = crate::tls_provider().as_ref().clone().install_default();
        let path = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
            .join("WattLite")
            .join("Data")
            .join("Plugins")
            .join("Accelerator")
            .join("SteamTools.Certificate.pfx");
        let ca = CaAuthority::from_pfx_file(&path, "").unwrap();
        ca.server_config_for_host("store.steampowered.com").unwrap();
    }
}
