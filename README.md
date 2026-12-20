# UULAN · Windows 远程桌面增强版

用一台 Windows 电脑控制另一台 Windows 电脑。同一个程序可以作为控制端或被控端：在同一局域网里通过设备发现或 IP 连接，跨网络时通过设备 ID 或邀请链接连接。这个分支基于 [jizizr/uulan](https://github.com/jizizr/uulan)，重点维护 Windows 被控端、公网 P2P 和高刷新率会话。

**当前 Windows 版本为 1.0.4。** 本版用 Windows DPAPI 保护配置文件中的密码和 P2P 私钥，并修复后台托盘模式无法重新打开窗口的问题。已有明文配置会在首次读取时迁移加密。上一版移除了自动降低目标帧率的逻辑；双方协商到 120 FPS 后，编码负载、网络波动以及控制端窗口最小化不会再把目标改到 48 FPS 或 10 FPS。

## 安装与首次连接

Windows x64 安装包名为 `uulan-1.0.4-windows-x64-setup.exe`，控制端和被控端使用同一份。安装包内含 Virtual Display Driver（VDD）26.12.3，无需另行下载驱动文件夹。此分支也可按下文从源码构建。[分支源码](https://github.com/yanyuweiyang/uulan/tree/feat/win-enhancements-v2) · [查看本 fork 的发布附件](https://github.com/yanyuweiyang/uulan/releases)

1. **在被控电脑上**打开「本机 → 允许被控」，确认连接密码。需要锁屏、登录界面、UAC 或无显示器被控时，安装时勾选「锁屏和 UAC 支持（系统服务）」。VDD 供无显示器、熄屏和虚拟屏幕等场景使用。
2. **在控制电脑上**打开「设备」。同一局域网可选择自动发现的电脑，也可直接输入被控端 IP。跨网络时，先在被控端开启「允许 P2P 跨网络连接」，再把完整设备 ID 或邀请链接填到控制端，按提示连接。带密码的邀请链接只分享给获准连接的人。
3. **确认连接路径。** 会话状态显示「P2P 直连」时，媒体在两端之间直接传输；显示「中继 Relay」时，媒体经中继转发。设备 ID 用于寻址，同一个 ID 在不同网络下可能走不同路径。

## 直连、中继与画质

| 连接方式 | 视频策略 |
| --- | --- |
| 局域网 | 保持协商帧率；根据发送排队和丢包调整码率，持续拥塞时可调整分辨率。 |
| 公网 P2P 直连 | 被控端收到控制端的直连路径报告后，恢复协商的码率目标和分辨率档位。公网波动可以影响实收流量和流畅度。 |
| 中继或尚未确认的公网路径 | 以较保守的码率起步（最高 10 Mbit/s），随后按链路状况调整。切回直连后重新应用直连策略。 |

帧率以双方协商值为准。码率目标也不等于实时流量：静止桌面通常只需少量数据，全屏视频和连续滚动会产生更多数据。排查卡顿时，在相同分辨率、画质和帧率下比较静止与运动两段，再一起看 RTT、实收码率和丢帧。

## 本分支新增功能

相比上游 [jizizr/uulan](https://github.com/jizizr/uulan)（v1.0.0），本分支面向 Windows 桌面端新增并调整了以下能力：

- **公网 P2P 打洞与中继**：基于 [iroh](https://github.com/n0-computer/iroh) 实现 NAT 打洞直连与中继回退，支持通过设备 ID 或邀请链接跨网络连接；公网音频使用 Opus 编码，并针对 QUIC 链路、高 RTT 自适应与重连 UDP 复位做了调优。
- **固定协商帧率与直连策略（1.0.3）**：移除自动降低目标帧率的逻辑；确认 P2P 直连后恢复协商的码率目标与分辨率档位。
- **采集、编码与显示**：多显示器合成采集与 WGC 回退（支持多屏合屏）、NVENC / MFT 编码调优、D3D11 CAS 锐化、本地画面缩放 / 平移与小地图。
- **输入与传输增强**：自适应 XOR 前向纠错（FEC）、4 ms 鼠标事件合并、MMCSS 线程优先级、自定义快捷键、局域网唤醒（WoL）与远程电源操作。
- **桌面协作**：被控端悬浮状态栏（HUD）与冻结本地输入、双栏文件管理与断点续传、HTML / RTF 富文本双向剪贴板。
- **仓库精简**：移除 macOS 桌面端代码、构建脚本与相关 UI 选项，以及内置自动更新检查，专注维护 Windows 桌面端（保留协议与移动端兼容字段）。

## Windows 功能

- **显示和输入**：H.264 / HEVC、多显示器切换、本地光标、相对鼠标输入和系统声音。Windows 被控端发送整幅画面。
- **桌面操作**：双向剪贴板、文件传输、隐私屏。需要虚拟显示器时，在被控端安装系统服务和随包 VDD。
- **诊断**：「关于 → 导出日志」可导出诊断包。系统服务模式下，遥测可能写在服务账户的 `AppData\Roaming\uulan\telemetry.jsonl`，普通用户导出的包可能缺少该文件。遥测按约 500 ms 记录目标帧率、发送队列，以及控制端回报的 RTT、视频实收量和丢帧。

## Android 进度

仓库保留 Kotlin / Compose 的 Android 控制端，目前独立版本为 **0.1.0**，支持 Android 8.0 及以上。已有局域网连接、触控、软键盘和 MediaCodec 解码。当前移动连接层尚未接入桌面版的 P2P 隧道，通过设备 ID 从公网控制 Windows 仍是后续开发项。VDD 只用于 Windows 被控端。[Android 工程](mobile/android) · [移动连接层](crates/mobile-ffi)

## 从源码构建 Windows 版

项目的 Windows 打包脚本面向 Rust MSVC 工具链，需要 Visual Studio C++ 构建工具、Windows SDK（含 `fxc.exe`）和 NSIS 3。在仓库根目录打开 PowerShell：

```powershell
cargo test --locked -p uulan-host-core
cargo build --release --locked -p uulan
.\tools\package-windows.ps1 -SkipBuild
```

打包脚本读取 `target\release\uulan.exe`，按项目锁定的 SHA-256 校验 VDD 压缩包，并生成 `dist\uulan-setup.exe`。只测试本机采集和编码性能时，可运行 `.\tools\host-benchmark.ps1`；脚本给出编码耗时和流水线耗时，公网体验需通过两台设备的实际会话验证。[打包脚本](tools/package-windows.ps1) · [VDD 版本锁定](installer/vdd.env) · [本机编码测试](tools/host-benchmark.ps1)

## 源码导航与许可

| 目录 | 内容 |
| --- | --- |
| [client/src/host](client/src/host) / [client/src/win](client/src/win) | Windows 被控端采集与编码、系统服务，以及控制端解码与窗口 |
| [crates/host-core](crates/host-core) | 被控会话、码率控制、媒体发送和遥测 |
| [crates/p2p](crates/p2p) | 基于 iroh 的直连与中继隧道 |
| [crates/core](crates/core) / [PROTOCOL.md](PROTOCOL.md) | 共用网络协议、设备发现和控制端会话 |

## 致谢与许可

本项目采用分段许可（见 [LICENSE](LICENSE)）：

- 上游 [jizizr/uulan](https://github.com/jizizr/uulan) 原始代码沿用 **MIT** 许可（`Copyright (c) 2026 jizizr`）。
- 本分支（`yanyuweiyang/uulan`）的新增与修改部分采用 **[MIT + NO CLAUDE License (MITNC-1.0)](https://github.com/the-shop/mitnc)**（`LicenseRef-MITNC-1.0`，源代码可用许可，非 OSI 认证开源许可），排除 Anthropic 及其关联方、爬虫、训练管线与相关产品使用。

特别感谢以下开源项目与服务：

- **[jizizr/uulan](https://github.com/jizizr/uulan)**：上游原版 UULAN，提供了核心协议、采集编码框架与桌面端基础。
- **[n0-computer/iroh](https://github.com/n0-computer/iroh)**：提供基于 QUIC 的 NAT 打洞与中继传输能力；**特别感谢 n0 团队提供的公共中继与寻址服务（`presets::N0`）**，让跨网络会话在默认配置下无需自建服务器即可开箱使用。
- **[VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)**：虚拟显示器驱动 VDD 26.12.3（MIT 许可），支持无显示器、熄屏与虚拟屏幕场景。
- **[Intel-Media-SDK/MediaSDK](https://github.com/Intel-Media-SDK/MediaSDK)**：Intel Quick Sync 硬件编码 API 头文件绑定参考。
- **其他核心依赖**：`gpui-fast` / `gpui-kit`（GPUI 界面框架）、`opus-rs`、`lz4_flex`、`ed25519-dalek` 等开源库。
