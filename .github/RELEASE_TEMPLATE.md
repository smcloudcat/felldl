# Felldl v{{VERSION}}

[简体中文](#zh-cn) | [English](#en)

发布日期 / Published: {{PUBLISHED_DATE_YYYY_MM_DD}} (UTC)
Release: [v{{VERSION}}](https://github.com/smcloudcat/felldl/releases/tag/v{{VERSION}})

<a id="zh-cn"></a>
## 简体中文

### 版本摘要
{{ZH_USER_FACING_SUMMARY}}

### 变更内容
- {{ZH_CHANGE_WITH_USER_IMPACT_AND_AFFECTED_PLATFORM}}

### 下载与安装
从下方[下载文件](#assets)选择对应平台和架构；各文件用途见共享资产表。
- Windows：`win-x64.exe` 是便携版，下载后直接运行，不是安装器；需要 WebView2。
- macOS：按 Apple Silicon / Intel 选择 DMG，将应用拖入“应用程序”；当前未做 Developer ID 签名或公证，系统可能提示无法验证开发者。
- Linux：AppImage 添加执行权限后运行，或使用 deb 交给系统包管理器安装；运行环境要求见本版兼容性说明。
- Android：按设备 ABI 选择 APK；通过系统安装器安装，按需允许该来源安装应用。
- fdl / MCP：命令行工具与独立 stdio 服务；扩展 ZIP 解压后在浏览器开发者模式加载其中的 `extension/` 目录。

### 升级与兼容性
- {{ZH_UPGRADE_STEPS_DATA_COMPATIBILITY_AND_BREAKING_CHANGES}}
- {{ZH_PLATFORM_REQUIREMENTS_AND_ANDROID_REPLACEMENT_INSTALL_POLICY}}

### 校验与已知限制
| 验证项 | 本版状态 | 证据 / 范围 |
| --- | --- | --- |
| {{ZH_VERIFICATION_ITEM}} | {{ZH_EVIDENCE_BASED_STATUS_OR_NOT_TESTED}} | {{ZH_ACTUAL_SCOPE_AND_EVIDENCE}} |

- CI：{{CI_RESULT_AND_URL_ZH}}
- 未验证范围：{{ZH_UNTESTED_PLATFORMS_OR_SCENARIOS}}
- 已知限制与规避方式：{{ZH_KNOWN_LIMITATIONS_AND_WORKAROUNDS}}
- 更新清单仅签名覆盖 Windows、两个 macOS DMG、Linux AppImage、两个 Android APK 共 6 项主应用；deb、fdl、MCP 和扩展不在该清单内，清单签名不等于操作系统代码签名。

<a id="en"></a>
## English

### Summary
{{EN_USER_FACING_SUMMARY}}

### Changes
- {{EN_CHANGE_WITH_USER_IMPACT_AND_AFFECTED_PLATFORM}}

### Downloads & installation
Choose your platform and architecture from the shared [assets table](#assets) below.
- Windows: `win-x64.exe` is portable, not an installer. Download and run it; WebView2 is required.
- macOS: choose Apple Silicon or Intel, open the DMG, and drag the app into Applications. Current packages lack Developer ID signing and notarization, so macOS may warn that the developer cannot be verified.
- Linux: make the AppImage executable and run it, or install the deb using the system package manager. See this release's compatibility requirements.
- Android: choose the matching device ABI and use the system installer; allow installation from that source when required.
- fdl / MCP: command-line client and standalone stdio service. Extract the extension ZIP and load its `extension/` directory in the browser's developer mode.

### Upgrade & compatibility
- {{EN_UPGRADE_STEPS_DATA_COMPATIBILITY_AND_BREAKING_CHANGES}}
- {{EN_PLATFORM_REQUIREMENTS_AND_ANDROID_REPLACEMENT_INSTALL_POLICY}}

### Verification & known limitations
| Check | Release-specific status | Evidence / scope |
| --- | --- | --- |
| {{EN_VERIFICATION_ITEM}} | {{EN_EVIDENCE_BASED_STATUS_OR_NOT_TESTED}} | {{EN_ACTUAL_SCOPE_AND_EVIDENCE}} |

- CI: {{CI_RESULT_AND_URL_EN}}
- Untested scope: {{EN_UNTESTED_PLATFORMS_OR_SCENARIOS}}
- Known limitations and workarounds: {{EN_KNOWN_LIMITATIONS_AND_WORKAROUNDS}}
- The signed update manifest covers only six main-app files: Windows, both macOS DMGs, Linux AppImage, and both Android APKs. It excludes deb, fdl, MCP and the extension; manifest signing is not OS code signing.

<a id="assets"></a>
## Assets / 下载文件

| Platform / 平台 | 文件 / File | 用途 / Purpose |
| --- | --- | --- |
| Windows x64 | [Felldl-{{VERSION}}-win-x64.exe](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-win-x64.exe) | 便携主程序 / Portable app |
| macOS arm64 | [Felldl-{{VERSION}}-macos-arm64.dmg](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-macos-arm64.dmg) | Apple Silicon 应用 / App |
| macOS x64 | [Felldl-{{VERSION}}-macos-x64.dmg](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-macos-x64.dmg) | Intel 应用 / App |
| Linux x64 | [Felldl-{{VERSION}}-linux-x64.AppImage](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-linux-x64.AppImage) | AppImage 主程序 / App |
| Linux x64 | [Felldl-{{VERSION}}-linux-x64.deb](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-linux-x64.deb) | Debian 系安装包 / Debian-family package |
| Android arm64 | [Felldl-{{VERSION}}-android-arm64.apk](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-android-arm64.apk) | arm64-v8a 应用 / App |
| Android x86_64 | [Felldl-{{VERSION}}-android-x86_64.apk](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-android-x86_64.apk) | x86_64 应用 / App |
| Windows x64 | [fdl-{{VERSION}}-win-x64.exe](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/fdl-{{VERSION}}-win-x64.exe) | 命令行客户端 / CLI |
| macOS arm64 | [fdl-{{VERSION}}-macos-arm64](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/fdl-{{VERSION}}-macos-arm64) | 命令行客户端 / CLI |
| macOS x64 | [fdl-{{VERSION}}-macos-x64](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/fdl-{{VERSION}}-macos-x64) | 命令行客户端 / CLI |
| Linux x64 | [fdl-{{VERSION}}-linux-x64](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/fdl-{{VERSION}}-linux-x64) | 命令行客户端 / CLI |
| Windows x64 | [Felldl-{{VERSION}}-mcp-win-x64.exe](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-mcp-win-x64.exe) | 独立 MCP stdio 服务 / Standalone server |
| Browser / 浏览器 | [Felldl-{{VERSION}}-extension.zip](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/Felldl-{{VERSION}}-extension.zip) | 浏览器扩展 / Browser extension |
| Shared / 通用 | [update-manifest.json](https://github.com/smcloudcat/felldl/releases/download/v{{VERSION}}/update-manifest.json) | 六项主应用签名更新清单 / Signed manifest for six main-app files |
