# Windows 1.0.10 和 Android 0.2.5 测试包

- [Windows x64 安装包](uulan-1.0.10-windows-x64-setup.exe)
- [Windows x64 便携版](uulan.exe)，下载后直接运行
- [Android 控制端 APK](UULAN-Controller-0.2.5.apk)，适用于 Android 8.0 及以上的 ARM64 和 x86_64 设备
- [SHA-256 校验值](SHA256SUMS-1.0.10-0.2.5.txt)

## 安装与连接

电脑端任选安装包或便携版，打开「本机 → 允许被控」，再安装 Android 控制端。Android 0.2.5 可覆盖安装同一签名的 0.2.4。

Windows 1.0.10 支持离线编辑已保存的电脑，分别填写局域网校验码和密码，并为每台电脑单独设置画质。

Windows 1.0.9 对整个配置文件使用 DPAPI 加密。此分支 1.0.4 使用逐字段加密，两者格式不同。使用过 1.0.4 的设备请先备份原配置，并在独立 Windows 账户下测试。1.0.4 的加密字段尚未验证可直接迁移。

在手机「设备」页输入电脑的 IPv4 地址，再分别填写电脑「本机」页的 16 位局域网校验码和密码。应用优先尝试 UDP，查询或握手失败后通过 TCP 直连同一地址，默认端口为 47800。两条路径都通过 QUIC 验证身份并加密会话。

跨网连接使用完整设备 ID。可在「设置 → 跨网画质」选择「2K 120 帧 · 自适应」。实际帧率取决于网络和设备的采集、编码、解码及显示能力。

## 历史版本

- [Windows 1.0.9 x64 安装包](uulan-1.0.9-windows-x64-setup.exe)
- [Windows 1.0.9 和 Android 0.2.5 源码快照](uulan-windows-1.0.9-android-0.2.5-source.zip)，基于 [a73ffa8](https://github.com/yanyuweiyang/uulan/commit/a73ffa84e85e79280715c4627d9d00900b13ce00)，含[项目许可证](../LICENSE)
- [历史版本 SHA-256 校验值](SHA256SUMS-1.0.9-0.2.5.txt)
