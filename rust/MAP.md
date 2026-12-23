# WattLite Rust 重构地图

- 目标：将 [piehang/WattLite](../README.md) 重构为纯 Rust 独立 Windows 单文件 `.exe`（无 .NET 10 / 官方 DLL 依赖）。
- 决策索引：[DECISIONS.md](DECISIONS.md)（ADR-001 ~ ADR-006）
- 术语表：[GLOSSARY.md](GLOSSARY.md)
- 范围外：原版 `libs/`、`Steam++.Accelerator.exe`、`dotnetCampus.Ipc`、`MemoryPack`、`DotNetRuntime.cs`、`SubProcessArgs.cs`、`AssemblyInfo.Trademark.cs` 随纯 Rust 引擎替代而淘汰；`installer/WattLite.nsi` 暂不在首批交付。
- 交付物：`rust/app/target/release/WattLite.exe`（纯 Rust 单文件原生 `.exe`，内嵌 `app.ico`、`requireAdministrator` + `permonitorv2` 清单及 `domains.json`）

## 模块进度

| 模块 | 对应原版 | 状态 | 路径 |
| --- | --- | --- | --- |
| `log` | `Log.cs` | done | `rust/app/src/log.rs` |
| `catalog` | `DomainCatalog.cs` + `domains.json` | done | `rust/app/src/catalog.rs` |
| `hosts` | `HostsFile.cs` | done | `rust/app/src/hosts.rs` |
| `proxy_bypass` | `SystemProxyBypass.cs` | done | `rust/app/src/proxy_bypass.rs` |
| `cert` | 根证书迁移/加载/动态签发 | done | `rust/app/src/cert.rs` |
| `dns` | IP 直连 DoH（`223.5.5.5`） | done | `rust/app/src/dns.rs` |
| `proxy` | 替代 `Steam++.Accelerator.exe`（TLS + HTTP/1.1 + H2 + WS 反代） | done | `rust/app/src/proxy.rs` |
| `session` | `AcceleratorSession.cs` | done | `rust/app/src/session.rs` |
| `tray` | `TrayContext.cs` | done | `rust/app/src/tray.rs` |
| `main` | `Program.cs` + `app.manifest` + `app.ico` | done | `rust/app/src/main.rs` |
