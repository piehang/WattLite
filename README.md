# WattLite

从 [Watt Toolkit (Steam++)](https://github.com/BeyondDimension/SteamTools) 中剥离出来的轻量游戏加速器。

原版功能很多，但启动慢。这里只保留「游戏加速」这一件事：常驻系统托盘，启动后自动开启加速，退出时自动还原 hosts。

> **v1.1.0 起提供纯 Rust 独立版（`rust/app/`）**：连同反向代理引擎一并用 Rust 重写，彻底移除 `.NET 10` 运行时、`Steam++.Accelerator.exe`、`libs/` 39 个官方 DLL、`dotnetCampus.Ipc` 和 `MemoryPack` 依赖，产出约 **3.05 MB** 单文件原生 `WattLite.exe`（原 C# 版 ~206 MB）。根目录下的 C# 源码暂保留作参考。

## 功能

- 托盘常驻，启动即自动开启加速（无需手动点），原生 Win32 托盘，启动毫秒级
- 加速域名：Steam（含新版 Akamai / Fastly 静态 CDN）/ GitHub / Twitch / Origin / Uplay / Nexus Mods / Mod.io CDN（支持内嵌 [domains.json](domains.json) 与外部覆盖）
- 自动检测系统代理（如 Clash 等）并将加速域名加入 `ProxyOverride` 绕过列表，运行期每 5 秒巡检补写，退出时完整还原
- 启用 IPv4/IPv6 双栈监听（`[::]:80/443`）并同步写入 `127.0.0.1` 与 `::1` hosts 映射（不支持 IPv6 时自动回退纯 IPv4），保留 hosts 中非 UTF-8 注释
- 上游解析启用 IP 直连 DoH（`https://223.5.5.5/dns-query`，RFC 8484 POST），过滤回环地址防自环，避免 UDP 53 解析报错或污染
- 自研纯 Rust TLS 反向代理：支持自定义 SNI（`@domain` / 字面量）、`ignoreSsl`、多 IP TCP+TLS 回退、HTTP/1.1 + HTTP/2（`adaptive_window` + 15s 保活 + 失效重连与自动回退 HTTP/1.1）+ WebSocket 双向透传、HTTP `:80` → HTTPS 307 重定向
- 独立数据与证书目录（`%LOCALAPPDATA%\WattLite`），自动迁移/复用已有 `SteamTools.Certificate.pfx`（零弹窗即用，缺失或过期时回退生成独立 WattLite Root CA）
- 右键菜单：状态显示 / 启动加速 / 停止加速 / 查看日志（自动 2MB 轮转，支持 `WATTLITE_VERBOSE_LOG=1`）/ 打开程序目录 / 退出
- 退出时自动停止反向代理并还原 hosts 与代理绕过配置（含 3s 锁等待兜底清理、`WM_ENDSESSION` 与 15s 强退看门狗），不留残留

## 纯 Rust 版目录与构建

| 路径 | 说明 |
| --- | --- |
| `rust/app/` | 纯 Rust 独立版源码（`WattLite.exe`，零外部运行时依赖） |
| `rust/DECISIONS.md` | 架构决策记录（ADR-001 ~ ADR-006） |
| `rust/GLOSSARY.md` | 原版与 Rust 模块术语对照 |
| `rust/MAP.md` | 重构模块清单 |
| `domains.json` | 内置加速规则（编译期内嵌，亦可在 exe 目录或 `%LOCALAPPDATA%\WattLite\domains.json` 覆盖） |
| `*.cs`、`libs/`、`installer/` | 原 C# 薄壳版源码与依赖（保留作参考） |

```powershell
cd rust\app
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
# 产物：rust\app\target\release\WattLite.exe
```

## 原 C# 版工作原理（参考）

1. 以 IPC 服务端身份启动官方 `Steam++.Accelerator.exe` 子进程（`dotnetCampus.Ipc`）
2. 通过 `IReverseProxyService.StartProxyAsync` 下发精简后的加速项目（`domains.json`）
3. 子进程监听 80/443 做反向代理，本程序把对应域名写入 hosts 指向 127.0.0.1
4. 停止/退出时调用 `StopProxyAsync` 并删除 hosts 中的标记区块

为保证子进程的 `AssemblyInfo.ValidateAssembly` 版本校验通过，原 C# 程序集的 Title / Product / Company / Copyright / Description 必须与官方逐字一致。

## 说明

本项目为个人自用工具。`libs/` 内的二进制文件来自 Watt Toolkit（Steam++，GPL-3.0），版权归原作者所有。如原作者认为不妥请联系下架。
