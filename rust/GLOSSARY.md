# WattLite Rust 术语表

| 原版 C# / 领域术语 | 含义 | Rust 对应名称 |
| --- | --- | --- |
| `AccelerateProjectDTO` | 单条加速规则（匹配域、上游目标、SNI、忽略证书、监听域） | `catalog::AccelerateRule` |
| `GameGroups` | 保留的 8 个游戏分组（Steam 服务、Twitch 直播、Origin、Uplay、Roblox、Nexus Mods、Mod.io、Github） | `catalog::GAME_GROUPS` |
| `ProxyType` | 规则代理类型（0=Local 反代, 1=Direct/Redirect, 4=ServerAccelerate 跳过） | `catalog::ProxyType` |
| `FakeServerName` | 上游 TLS ClientHello SNI 伪装值（空 / `@domain` / 字面量） | `proxy::resolve_upstream_sni` |
| `HostsFile` | Windows `hosts` 文件标记区块管理与 `ipconfig /flushdns` | `hosts` 模块 |
| `SystemProxyBypass` | WinINet `ProxyOverride` 折叠规则、持久化与 5 秒巡检 | `proxy_bypass` 模块 |
| `SteamTools.Certificate.pfx` | 空密码 PKCS#12 根 CA 证书（优先复用/迁移） | `cert::CaAuthority` |
| `DefaultDohAddress` | IP 直连 DoH 解析地址（`https://223.5.5.5/dns-query`） | `dns::DohResolver` |
| `AcceleratorSession` | 反代服务启停、双栈绑定与回退、hosts/代理绕过编排 | `session::AcceleratorSession` |
| `TrayContext` | 系统托盘图标、中文菜单、自动启动、5 秒巡检与安全退出 | `tray` 模块 |
| `Log` | 2MB 轮转日志文件（`WattLite.log` / `WATTLITE_VERBOSE_LOG=1`） | `log` 模块 |
