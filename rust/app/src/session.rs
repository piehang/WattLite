use std::sync::Arc;
use std::time::Duration;

use crate::catalog;
use crate::cert::CaAuthority;
use crate::dns::{DohEndpoint, DohResolver};
use crate::hosts;
use crate::log;
use crate::proxy::ProxyServer;
use crate::proxy_bypass::{self, ProxyStatus};

pub struct AcceleratorSession {
    server: Option<ProxyServer>,
    pub last_proxy_status: ProxyStatus,
}

impl Default for AcceleratorSession {
    fn default() -> Self {
        Self::new()
    }
}

impl AcceleratorSession {
    pub fn new() -> Self {
        Self {
            server: None,
            last_proxy_status: ProxyStatus::default(),
        }
    }

    pub async fn start(&mut self) -> Result<ProxyStatus, String> {
        if self.server.is_some() {
            return Ok(self.last_proxy_status.clone());
        }

        let loaded = tokio::task::spawn_blocking(catalog::load)
            .await
            .map_err(|e| format!("加载域名任务异常: {e}"))??;
        if loaded.rules.is_empty() {
            return Err("加速项目为空".to_string());
        }
        let domains = catalog::collect_hosts_domains(&loaded.rules);

        let ca = Arc::new(
            tokio::task::spawn_blocking(CaAuthority::load_or_create)
                .await
                .map_err(|e| format!("加载根证书任务异常: {e}"))??,
        );
        let resolver = Arc::new(DohResolver::new(DohEndpoint::default())?);

        let server = ProxyServer::start_default(loaded.rules, ca, resolver).await?;
        let dual_stack = server.dual_stack;

        let domains_apply = domains.clone();
        let apply_res =
            tokio::task::spawn_blocking(move || hosts::apply(&domains_apply, dual_stack))
                .await
                .map_err(|e| format!("写入 hosts 任务异常: {e}"))?;
        if let Err(e) = apply_res {
            server.stop().await;
            let _ = tokio::task::spawn_blocking(|| {
                let _ = hosts::remove();
                proxy_bypass::restore();
            })
            .await;
            return Err(e);
        }

        log::write(&format!(
            "hosts 已写入 {} 个域名（{}）",
            domains.len(),
            if dual_stack {
                "IPv4 127.0.0.1 + IPv6 ::1 双栈"
            } else {
                "仅 IPv4 127.0.0.1"
            }
        ));

        let domains_bypass = domains;
        let status = tokio::task::spawn_blocking(move || proxy_bypass::apply(&domains_bypass))
            .await
            .map_err(|e| format!("应用代理绕过任务异常: {e}"))?;
        self.last_proxy_status = status.clone();
        self.server = Some(server);
        Ok(status)
    }

    pub async fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = tokio::time::timeout(Duration::from_secs(8), server.stop()).await;
        }
        let _ = tokio::task::spawn_blocking(|| {
            match hosts::remove() {
                Ok(()) => log::write("hosts 已清理"),
                Err(e) => log::write(&format!("清理 hosts 失败: {e}")),
            }
            proxy_bypass::restore();
        })
        .await;
        self.last_proxy_status = ProxyStatus::default();
    }
}
