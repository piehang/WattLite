# WattLite Rust 重构决策记录（ADRs）

## ADR-001: 采用纯 Rust 独立版架构
Status: accepted (2026-12-23)
Context: 原版 [WattLite](../README.md) 是约 1,114 LOC 的 C# WinForms 托盘薄壳，依赖 `dotnetCampus.Ipc`、`MemoryPack`、`AssemblyInfo.ValidateAssembly`、`libs/` 下 39 个预编译官方 DLL、闭源打包的 `Steam++.Accelerator.exe` 与 `.NET 10` 运行时。本机无 .NET SDK 且仓库不含 `Accelerator/`、`dotnet/`。
Decision: 采用路线 A，连同反向代理引擎一并用纯 Rust 重写（`tokio` + `hyper` + `hyper-util` + `rustls` + `tokio-rustls` + `rcgen` + `p12-keystore` + 原生 Win32 托盘），彻底移除 `.NET 10`、`Steam++.Accelerator.exe`、`libs/`、`dotnetCampus.Ipc` 和 `MemoryPack` 依赖。
Consequences: 交付单一原生 `.exe`（无外部运行时依赖），启动极快、内存占用极低；同时需自行实现 PKCS#12/CA 证书读取与动态签发、IP 直连 DoH、自定义 SNI 与 `ignoreSsl`、HTTP/1.1 + HTTP/2 + WebSocket 反向代理。

## ADR-002: 根证书复用、迁移与兜底生成策略
Status: accepted (2026-12-23)
Context: 本机 `%LOCALAPPDATA%\WattLite\Data\Plugins\Accelerator\SteamTools.Certificate.pfx` 与 Windows 根证书库中已存在 `SteamTools Certificate`（有效期至 2027 年，空密码）；原版也会从 `%LOCALAPPDATA%\Packages\4651ED44255E.47979655102CE_k6txddmbb6c52\LocalState\Plugins\Accelerator\` 迁移旧根证书。
Decision: 启动时优先加载 `%LOCALAPPDATA%\WattLite\Data\Plugins\Accelerator\SteamTools.Certificate.pfx`（不存在时从旧版 Microsoft Store 目录迁移），复用空密码 PKCS#12 根证书做到零弹窗即用；仅当两者均不存在或无法解析时，使用 `rcgen` 生成独立 WattLite Root CA（保存至 `%LOCALAPPDATA%\WattLite\Data\Plugins\Accelerator\WattLite.Certificate.pfx` / `.cer` 或 PEM + `.cer`），并在具备管理员权限时通过 Windows CryptoAPI/certutil 安装至受信任根证书颁发机构。绝不在日志或源码中打印私钥内容。
Consequences: 现有 Watt Toolkit / WattLite 用户无需重新信任证书即可平滑运行；新用户也能开箱即用。

## ADR-003: `domains.json` 内嵌与可选外部覆盖
Status: accepted (2026-12-23)
Context: 原版将 `domains.json` 作为嵌入资源编译进程序集，仅保留 8 个游戏分组并跳过 `disabled == true` 和 `proxyType == 4`（需官方令牌的服务端代理）。
Decision: 编译期通过 `include_str!` 内嵌原版 `domains.json`；运行时若存在 `<exe目录>\domains.json` 或 `%LOCALAPPDATA%\WattLite\domains.json`（按 exe 目录 → LocalAppData → 内嵌顺序），优先加载外部文件以便维护域名规则。过滤规则与原版保持逐字一致。
Consequences: 零配置即可工作，同时支持免重编更新规则。

## ADR-004: 保持外部兼容契约
Status: accepted (2026-12-23)
Context: 用户要求与原版无缝兼容（可能与现有 WattLite 并存或后续替换）。
Decision: 逐项保持：
- CLI 参数：`--cleanup`、`--selftest [seconds]`
- 单实例互斥锁：`Global\WattLite.SingleInstance`
- hosts 标记：`# >>> WattLite 加速开始 >>>` / `# <<< WattLite 加速结束 <<<`，双栈 `[::]` 监听时写入 `127.0.0.1` 与 `::1`，IPv6 不可用或绑定失败时自动回退纯 IPv4 `0.0.0.0`
- 系统代理绕过：`HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings\ProxyOverride`，仅折叠 12 个专属根域（绝不宽配 `akamaihd.net` 等公共 CDN），保持 `<local>` 在末尾，状态持久化于 `%LOCALAPPDATA%\WattLite\proxy_bypass.json`，运行期每 5 秒巡检补写，停止/退出/启动恢复时还原
- 日志：`<exe目录>\WattLite.log`，超过 2MB 轮转至 `WattLite.log.old`，支持 `WATTLITE_VERBOSE_LOG=1`
- UAC 清单：`requireAdministrator` + `PerMonitorV2` DPI + 嵌入 `app.ico`
- 中文托盘菜单：状态显示 / 启动加速 / 停止加速 / 查看日志 / 打开程序目录 / 退出（含双击切换、气泡提示、启动 300ms 自动开启、退出防卡死与 15s 强退兜底）
Consequences: 可直接替代原版使用并清理原版残留的 hosts / `ProxyOverride` 条目。

## ADR-005: 目录布局、交付物与验证边界
Status: accepted (2026-12-23)
Context: 本机无 .NET SDK 且仓库缺少 `Accelerator/` 与 `dotnet/`，无法编译运行原版 C# 程序进行 `rust-anything` FFI / `app record` 对拍录制。
Decision: Rust 源码放在 `WattLite/rust/app/`（保留上层 C# 源码作参考），产出单文件 Release `.exe`（不改动现有安装目录，待用户验证后决定切换）。验证采用 Rust 单元测试 + 真实本地回环集成测试（DoH DNS 线协议解析、CA 签名/PFX 解析、动态签发叶子证书、自定义 SNI / `ignoreSsl` / HTTP1.1 + HTTP/2 + WebSocket 反代、hosts 剥离与写入、`ProxyOverride` 折叠与去重、规则加载）+ `--selftest` 冒烟，并在独立审查后交付。明确记录未进行原版 C# 运行时对拍的边界。
Consequences: 在当前工具链下完成可证明的高质量纯 Rust 重构；不伪造或放松 `rust-anything` 对拍门禁。

## ADR-006: `ProxyType`、`fakeServerName` 与 DoH 语义
Status: accepted (2026-12-23)
Context: `domains.json` 中启用规则仅出现 `proxyType = 0`（本地反代 `Local`）与 `proxyType = 1`（直连/重定向 `Direct`/`Redirect`），所有规则 `port = 443`，且 `proxyType = 1` 项同样携带 `forward`、`fakeServerName` 与 `ignoreSsl`（如 `passport.twitch.tv -> passttv.steam302.xyz`）。`fakeServerName` 取值有空字符串、`@domain` 与字面量（如 `steamstore-a.akamaihd.net`、`Github`）。
Decision:
- `proxyType = 4`（`ServerAccelerate`）与 `disabled = true` 跳过（与原版一致）。
- `proxyType = 0` 与 `proxyType = 1` 均通过本地 TLS 反向代理转发至 `forward` 上游（`forward` 可为 IP 或域名；域名经 IP 直连 DoH `https://223.5.5.5/dns-query` 解析，避开 UDP 53 污染）；若 `forward` 为 IP 且无 `Host` 覆盖，仍保持原始请求 `Host` 头转发；对 `proxyType = 1`（以及 `proxyType = 0`）均使用配置的 `fakeServerName` 作为上游 TLS SNI：
  - `fakeServerName == "@domain"` → 使用客户端请求的原始域名（`Host`/SNI）
  - `fakeServerName` 非空 → 使用该字面量（如 `"steamstore-a.akamaihd.net"`、`"Github"` 均符合 DNS 标签规范，可直接作为 `rustls` `ServerName`；若外部 `domains.json` 填入非法非 DNS 字节则显式报错，不静默篡改 TLS ClientHello）
  - `fakeServerName` 为空 → 使用原始域名（`proxyType = 0`）或优先使用 `forward` 域名（`proxyType = 1` 若 `forward` 不是 IP）。
- `ignoreSsl == true` 时对上游使用自定义 `ServerCertVerifier` 跳过证书验证；`ignoreSsl == false` 时使用 `webpki-roots` 正常校验（校验证书链与 SNI）。
- 上游 HTTP 支持 HTTP/1.1 与 ALPN `h2` / `http/1.1` 协商，并在 `Upgrade: websocket`（HTTP/1.1）时执行双向流式隧道透传。
Consequences: 覆盖 `domains.json` 全部启用游戏规则（Steam、Twitch、Origin、Uplay、GitHub、Nexus Mods、Mod.io）的真实 SNI 与 CDN 行为。
