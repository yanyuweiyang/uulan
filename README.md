# UULAN · Windows 远程桌面增强版

> 轻量、低延迟、免自建服务器的 Windows 远程桌面工具。  
> 基于 [jizizr/uulan](https://github.com/jizizr/uulan) 二次开发，专注维护 **Windows 桌面端**、**公网 P2P 打洞** 与 **高刷新率会话**。

**当前 Windows 版本：`1.0.3`** · [分支源码](https://github.com/yanyuweiyang/uulan/tree/feat/win-enhancements-v2) · [Releases 下载](https://github.com/yanyuweiyang/uulan/releases) · [网络协议](PROTOCOL.md) · [许可说明](LICENSE)

---

## 核心亮点

- **开箱即用的跨网连接**：同一局域网自动发现或直输 IP；跨网络使用设备 ID 或邀请链接，基于 [iroh](https://github.com/n0-computer/iroh) 自动 NAT 打洞直连，无法直连时回退公益中继，无需公网 IP、端口映射或自建中转服务器。
- **锁定协商帧率**：1.0.3 移除自动降帧逻辑——协商为 120 FPS 后，编码负载、网络波动或窗口最小化均不会把目标帧率改到 48 FPS / 10 FPS。
- **硬件编解码与显示增强**：支持 H.264 / HEVC（NVENC / MFT 调优）、D3D11 CAS 锐化、本地缩放/平移与小地图、多显示器切换与合屏、本地光标、相对鼠标输入及系统声音。
- **无显示器与系统级控制**：安装包内置 **Virtual Display Driver（VDD）26.12.3**，熄屏或无显示器也能正常被控；勾选系统服务后支持锁屏、登录界面与 UAC 界面操作。
- **端到端加密**：P2P 隧道采用 QUIC + TLS 1.3 加密并以设备公钥（`EndpointId`）验签，即使走中继也只转发密文。

---

## 相比上游的新增功能

相比上游 [jizizr/uulan](https://github.com/jizizr/uulan)（v1.0.0），本分支重点增加与调整了以下内容：

| 类别 | 改动内容 |
| --- | --- |
| **公网 P2P** | 接入 `iroh` NAT 打洞与中继回退，支持设备 ID / 邀请链接连接；公网音频改用 Opus 编码；针对 QUIC 低延迟、高 RTT 自适应与重连 UDP 复位进行调优 |
| **帧率与码率策略** | 1.0.3 取消自动降帧；收到控制端直连路径报告后立即恢复协商码率与分辨率档位 |
| **采集与显示** | 多显示器合成采集与 WGC 回退（支持多屏合屏）、NVENC / MFT 编码调优、D3D11 CAS 锐化、本地画面缩放 / 平移与小地图 |
| **输入与传输** | 自适应 XOR 前向纠错（FEC）、4 ms 鼠标事件合并、MMCSS 线程优先级、自定义快捷键、局域网唤醒（WoL）与远程电源操作 |
| **桌面协作** | 被控端悬浮状态栏（HUD）与冻结本地输入、双栏文件管理与断点续传、HTML / RTF 富文本双向剪贴板 |
| **仓库精简** | 移除 macOS 桌面端代码、构建脚本与相关 UI 选项及内置自动更新检查，专注 Windows 桌面端（保留协议与移动端兼容字段） |

---

## 快速开始

### 1. 安装

从 [Releases](https://github.com/yanyuweiyang/uulan/releases) 下载 `uulan-1.0.3-windows-x64-setup.exe`。控制端和被控端使用**同一个安装包**，已内置 VDD 26.12.3，无需额外下载驱动。

### 2. 配置被控端

1. 打开「**本机 → 允许被控**」，确认连接密码。
2. 需要控制**锁屏、登录界面、UAC**，或电脑**无显示器 / 熄屏**时，在安装向导勾选「锁屏和 UAC 支持（系统服务）」。

### 3. 发起连接

在控制端打开「**设备**」：
- **局域网**：直接选择自动发现的电脑，或输入被控端 IP。
- **跨网络**：在被控端开启「允许 P2P 跨网络连接」，复制完整设备 ID 或邀请链接到控制端发起连接。

> [!TIP]
> 会话状态显示 **「P2P 直连」** 表示媒体在两端间直接传输；显示 **「中继 Relay」** 表示经中继转发。带密码的邀请链接请仅分享给获准连接的人。

---

## 连接模式与画质策略

| 连接方式 | 视频策略 |
| --- | --- |
| **局域网** | 保持协商帧率；根据发送排队和丢包调整码率，持续拥塞时可调整分辨率 |
| **公网 P2P 直连** | 被控端收到直连路径报告后，恢复协商的码率目标和分辨率档位 |
| **中继 / 未确认路径** | 以较保守的码率起步（最高 10 Mbit/s），随后按链路状况调整；切回直连后重新应用直连策略 |

- 实际帧率仍取决于屏幕刷新、采集、编码、传输与解码能力。
- 目标码率不等于实时流量：静止桌面通常只需很少带宽，全屏视频或连续滚动会产生更多数据。排查卡顿时，建议在相同分辨率、画质和帧率下对比静止与运动两段，并结合 RTT、实收码率与丢帧定位。

---

## 安全性说明

- **传输内容加密**：基于 `iroh` 的 QUIC + TLS 1.3（`tls-ring`）端到端加密与公钥身份校验，**公益中继服务器只转发加密密文**，看不到屏幕画面、键鼠输入、剪贴板、文件或连接密码，也无法伪造设备身份。
- **元数据提示**：使用默认公益中继时，中继服务器可以看到双方公网 IP/端口、`EndpointId`、连接时间与流量大小。若需隐藏此类元数据，可在「中继 URL」中填写自建的 `iroh-relay` 地址。
- **使用建议**：请勿在公开场合泄露完整设备 ID 或带密码的邀请链接。

---

## 诊断与日志

- 在主界面打开「**关于 → 导出日志**」可导出诊断包。
- 系统服务模式下，遥测文件可能位于服务账户的 `AppData\Roaming\uulan\telemetry.jsonl`，普通用户导出的诊断包可能不包含该文件。
- 遥测约每 `500 ms` 记录一次目标帧率、发送队列以及控制端回报的 RTT、视频实收量与丢帧。

---

## Android 客户端进度

仓库保留 Kotlin / Compose 编写的 Android 控制端（独立版本 **`0.1.0`**，支持 Android 8.0+），已支持局域网连接、触控、软键盘与 MediaCodec 解码。

目前移动连接层尚未接入桌面端 P2P 隧道，通过设备 ID 公网控制 Windows 仍在规划中；VDD 仅用于 Windows 被控端。[Android 工程](mobile/android) · [移动连接层](crates/mobile-ffi)

---

## 从源码构建（Windows）

依赖：Rust MSVC 工具链、Visual Studio C++ 构建工具、Windows SDK（含 `fxc.exe`）以及 NSIS 3。在仓库根目录打开 PowerShell：

```powershell
cargo test --locked -p uulan-host-core
cargo build --release --locked -p uulan
.\tools\package-windows.ps1 -SkipBuild
```

- 打包脚本读取 `target\release\uulan.exe`，按锁定的 SHA-256 校验 VDD 压缩包后生成 `dist\uulan-setup.exe`。
- 仅测试本机采集与编码性能时，可运行 `.\tools\host-benchmark.ps1`（实际公网体验仍需两台设备联测）。
- 相关脚本：[tools/package-windows.ps1](tools/package-windows.ps1) · [installer/vdd.env](installer/vdd.env) · [tools/host-benchmark.ps1](tools/host-benchmark.ps1)

---

## 项目结构

| 目录 | 说明 |
| --- | --- |
| [client/src/host](client/src/host) / [client/src/win](client/src/win) | Windows 被控端采集、编码、系统服务，以及控制端解码与窗口 |
| [crates/host-core](crates/host-core) | 被控会话、码率控制、媒体发送与遥测 |
| [crates/p2p](crates/p2p) | 基于 `iroh` 的 P2P 直连与中继隧道 |
| [crates/core](crates/core) / [PROTOCOL.md](PROTOCOL.md) | 共用网络协议、设备发现与控制端会话 |
| [crates/ui](crates/ui) | 基于 GPUI 的桌面主界面、设置页与系统托盘 |

---

## 许可与致谢

### 许可说明

本项目采用分段许可（完整条款见 [LICENSE](LICENSE)）：

- **上游原始代码**（[jizizr/uulan](https://github.com/jizizr/uulan)）：沿用 **MIT** 许可（`Copyright (c) 2026 jizizr`）。
- **本分支新增与修改部分**（`yanyuweiyang/uulan`）：采用 **[MIT + NO CLAUDE License (MITNC-1.0)](https://github.com/the-shop/mitnc)**（`LicenseRef-MITNC-1.0`，源代码可用许可，非 OSI 认证开源许可），排除 Anthropic 及其关联方、爬虫、训练管线与相关产品使用。

### 致谢

- **[jizizr/uulan](https://github.com/jizizr/uulan)**：上游原版 UULAN，提供了核心协议、采集编码架构与桌面端基础。
- **[n0-computer/iroh](https://github.com/n0-computer/iroh)**：提供基于 QUIC 的 NAT 打洞与中继传输能力；**特别感谢 n0 团队提供的公共中继与寻址服务（`presets::N0`）**，让跨网络会话在默认配置下无需自建服务器即可开箱使用。
- **[VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)**：虚拟显示器驱动 VDD 26.12.3（MIT 许可），支持无显示器、熄屏与虚拟屏幕场景。
- **[Intel-Media-SDK/MediaSDK](https://github.com/Intel-Media-SDK/MediaSDK)**：Intel Quick Sync 硬件编码 API 头文件绑定参考。
- **其他核心开源依赖**：`gpui-fast` / `gpui-kit`（GPUI 界面框架）、`opus-rs`、`lz4_flex`、`ed25519-dalek` 等。
