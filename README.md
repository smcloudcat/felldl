<div align="center">

# Felldl

**跨平台下载管理器，共享 Rust 引擎与 React 界面。**

[简体中文](README.md) · [English](README.en.md)

[![Release](https://img.shields.io/github/v/release/smcloudcat/felldl)](https://github.com/smcloudcat/felldl/releases/latest)
[![CI](https://github.com/smcloudcat/felldl/actions/workflows/ci.yml/badge.svg)](https://github.com/smcloudcat/felldl/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](Cargo.toml)

[下载最新版本](https://github.com/smcloudcat/felldl/releases/latest) · [版本记录](releases/README.md) · [报告问题](https://github.com/smcloudcat/felldl/issues) · [发布规范](.github/RELEASING.md)

</div>

## 项目简介

Felldl 面向 Windows、macOS、Linux 和 Android 提供下载管理。图形界面、无界面命令行 `fdl` 和 MCP 接口复用同一套 Rust 引擎；浏览器扩展可将下载交给正在运行的应用。

## 主要功能

| 类别 | 能力 |
| --- | --- |
| 下载引擎 | HTTP/HTTPS 分段并发、断点续传、失败重试、全局与单任务限速、并发队列、定时任务 |
| 协议与资源 | FTP/FTPS、SFTP、BitTorrent/磁力；网页资源分析、站点抓取与 HLS 下载 |
| 任务管理 | 分类、搜索、批量操作；移除任务或连同本地文件删除 |
| 网络配置 | 代理、Cookie/Referer、自定义请求头、认证与镜像配置；自定义 DNS（UDP/TCP）与 DoH（如 `https://doh.lwcat.cn/dns-query`） |
| 浏览器集成 | Chrome/Edge MV3 扩展、下载接管与多链接批量添加；应用离线时保留浏览器原生下载 |
| 命令行与 AI | `fdl` 独立下载或控制应用；内嵌 MCP HTTP 端点及可选 stdio 桥接程序 |
| 界面与外观 | 中英文界面、浅深主题、薄荷绿与自定义强调色、背景图与毛玻璃、设置自动保存 |
| 更新与桌面集成 | 检查更新、签名更新清单、多线路续传；桌面托盘、通知与单实例 |
| 诊断工具 | 开发模式下把 info/debug 日志写入本地文件，查看崩溃报告（Rust panic + 前端 JS 错误），一键导出脱敏诊断包 |

分段下载依赖服务器的 Range 支持。不同协议、媒体源和操作系统的行为可能不同；HLS 支持不代表可以下载任意视频或绕过 DRM。请仅下载有权访问的内容。

## 下载与安装

以 [最新 Release](https://github.com/smcloudcat/felldl/releases/latest) 的 **Assets** 为准，文件名中的 `<version>` 替换为对应版本号。

| 平台 / 组件 | 文件名 | 使用方式 |
| --- | --- | --- |
| Windows x64 | `Felldl-<version>-win-x64.exe` | 便携程序，直接运行；不是安装器，需要 WebView2 |
| macOS Apple Silicon | `Felldl-<version>-macos-arm64.dmg` | 打开镜像，将应用拖入 Applications |
| macOS Intel | `Felldl-<version>-macos-x64.dmg` | 同上，选择与处理器匹配的架构 |
| Linux x64 | `Felldl-<version>-linux-x64.AppImage` | 赋予执行权限后运行 |
| Debian / Ubuntu x64 | `Felldl-<version>-linux-x64.deb` | 通过系统软件安装器或 `apt` 安装 |
| Android arm64 | `Felldl-<version>-android-arm64.apk` | 安装到 arm64 设备，按系统提示授权 |
| Android x86_64 | `Felldl-<version>-android-x86_64.apk` | 用于匹配该架构的设备或模拟器 |
| 命令行 | `fdl-<version>-<platform>-<arch>[.exe]` | Windows、macOS 与 Linux 的独立命令行程序 |
| MCP stdio 桥 | `Felldl-<version>-mcp-win-x64.exe` | Windows 预编译包；其他平台可从源码构建 |
| 浏览器扩展 | `Felldl-<version>-extension.zip` | 解压后加载包含 `manifest.json` 的目录 |

- **macOS**：当前发布包没有 Apple 开发者签名或公证。只对已核验来源的程序按系统安全提示打开；应用更新清单签名不等同于操作系统代码签名。
- **Linux**：AppImage 所需运行库因发行版而异。托盘依赖 AppIndicator；不可用时关闭窗口可能直接退出。
- **Android**：项目 `minSdk=24`（Android 7.0），不代表所有设备都完成实测。安装 APK 或更新时可能需要允许“安装未知应用”；后台行为和目录访问受系统限制。
- **请求头**：可在新建任务、CLI（`-H`）或 API 中逐条添加自定义请求头。它们与凭据一起加密保存、不出现在任务列表快照里，并且只发送给任务的原始来源；跳转到其他主机、端口或协议时会被丢弃。`Host`、`Range`、`Content-Length` 等由引擎控制的头会被拒绝。
- **旧版本**：附件与支持范围以各版本记录为准，不能用当前矩阵推断旧版本。

## 快速开始

### 图形界面

1. 启动应用，确认设置中的下载目录。
2. 新建任务，粘贴下载地址并按需调整连接数、限速或定时。
3. 在下载列表中查看进度、暂停、继续或打开已完成文件。
4. 设置会自动保存；外观修改即时预览，保存失败时可查看提示并重试。

### 命令行

```bash
# 独立下载；匹配到同一地址与输出目录的历史任务时可续传
fdl download https://example.com/file.iso -o ./downloads -c 16

# 以下命令控制正在运行且已启用本地接口的应用
fdl add https://example.com/file.zip
fdl list --json
fdl get <task-id>
fdl pause <task-id>
fdl resume <task-id>
fdl stats
```

`fdl cancel --delete-file <task-id>` 会同时删除任务与文件，请谨慎使用。独立下载使用 `<数据目录>/cli` 任务库，不与界面任务库混写。重定向或签名地址变化可能无法匹配原任务；完成任务的“跳过”仅按文件大小检查，不代表重新核验文件哈希。参数详见 `fdl --help` 和 `fdl download --help`。

### 浏览器扩展

1. 下载扩展 ZIP 并解压，或使用源码的 `extension/` 目录。扩展需要读取匹配站点与 Cookie 的权限，用于交接登录态下载；仅在信任该用途时启用。
2. 打开 `chrome://extensions/` 或 `edge://extensions/`，启用开发者模式，加载包含 `manifest.json` 的目录。
3. 启动 Felldl，在“设置 → 浏览器集成”启用本地接口，复制端口和 Token。
4. 在扩展设置中填入相同端口和 Token。

更改本地接口开关或端口后需要重启应用；端口被占用时可能使用备用端口，请以设置页显示的实际地址为准。扩展仅接管受支持的 HTTP/HTTPS 下载。Cookie、Token 和认证信息属于敏感数据，不要粘贴到公开 Issue 或日志。

### MCP 接入

内嵌端点使用 **Streamable HTTP**。应用运行并启用本地接口后，将设置页显示的完整地址交给支持该传输的客户端：

```text
http://127.0.0.1:8899/mcp?token=<YOUR_TOKEN>
```

实际端口以设置页为准。端点仅绑定回环地址，需要 Token；不提供服务端主动推送的 SSE 流（`GET /mcp` 返回 405）。Token 变更立即生效，需同步客户端；stdio 桥接程序在启动时读取 Token，变更后应重启桥接进程。各客户端配置格式不同，请使用其 HTTP MCP 配置入口，而非直接套用其他客户端的配置结构。

仅支持 stdio 的客户端可使用桥接程序，例如：

```json
{
  "mcpServers": {
    "felldl": {
      "command": "/absolute/path/to/felldl-mcp",
      "args": []
    }
  }
}
```

Windows 的 `command` 应填写实际 `.exe` 路径。桥接程序依赖正在运行的 Felldl，端口与 Token 的读取优先级为：`--port` / `--token` → `FELLDL_PORT` / `FELLDL_TOKEN` → 应用设置文件。

工具包括添加、列出、查询、暂停、继续、取消下载及统计。需要从电脑访问 Android 上的端点时，可在已连接设备上使用 `adb forward tcp:8899 tcp:8899`；存在端口冲突时应调整转发端口和客户端地址。

## 从源码构建

以下命令均从仓库根目录执行。推荐 **Node.js 22**（与 CI 一致）和当前稳定版 Rust；仓库尚未声明经过验证的最低 Rust 版本。桌面构建还需要相应平台的 Tauri 系统依赖，Windows 需要 MSVC 构建工具与 WebView2。

```bash
npm --prefix ui ci

# 开发模式；使用仓库锁定的本地 Tauri CLI
./ui/node_modules/.bin/tauri dev

# Windows：生成 NSIS / MSI 安装包
./ui/node_modules/.bin/tauri build

# 命令行与 MCP 桥接程序
cargo build --release --locked -p felldl-cli -p felldl-mcp
```

Windows PowerShell 下可运行 `& .\ui\node_modules\.bin\tauri.cmd dev` 或将 `dev` 替换为 `build`。便携版构建不需要下载 NSIS/WiX 打包工具：

```bash
npm --prefix ui run build
cargo build --release --locked -p felldl --features custom-protocol
```

Windows 便携产物为 `target/release/felldl.exe`；安装包在 `target/release/bundle/`。发布版必须嵌入前端，不能把依赖 `localhost:1420` 的开发资源分发给用户。

### macOS 与 Linux

macOS 在对应系统构建 `.dmg`。Linux 发布流程使用 Ubuntu 22.04；其系统依赖与命令见 [发布工作流](.github/workflows/release.yml)：

```bash
# Debian / Ubuntu 构建依赖
sudo apt-get update
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf libssl-dev file

# 根据当前构建系统选择其中一条
./ui/node_modules/.bin/tauri build --bundles dmg
./ui/node_modules/.bin/tauri build --bundles deb,appimage
```

平台配置在 `src-tauri/tauri.macos.conf.json` 与 `src-tauri/tauri.linux.conf.json`。GitHub Actions 负责正式发布的 macOS 双架构与 Linux 产物。

### Android

在 Windows PowerShell 中使用受版本控制的脚本，不建议省略生成环境和版本信息后手工打包：

```powershell
# 设置 JAVA_HOME、ANDROID_HOME，并准备 Android SDK / NDK / cargo-ndk
.\scripts\setup-android.ps1

# 分别构建签名发布包
.\scripts\build-android.ps1 -Release -Abi arm64
.\scripts\build-android.ps1 -Release -Abi x86_64
```

当前脚本默认 SDK platform 36、Build Tools 37.0.0、NDK 30.0.16248370、CMake 4.1.2。配置与当前 Gradle/AGP 兼容的 JDK 并设置 `JAVA_HOME`；脚本提示 17+，具体兼容要求以 Gradle/AGP 为准。构建脚本选择的 NDK 与 Gradle/AGP 的内部配置应分别核对。版本可通过脚本参数调整，精确定义以脚本为准。

签名材料通过已忽略的 `src-tauri/gen/android/keystore.properties`，或 `FELLDL_KEYSTORE_FILE`、`FELLDL_KEYSTORE_PASSWORD`、`FELLDL_KEY_ALIAS`、`FELLDL_KEY_PASSWORD` 四个环境变量提供，参考同目录的 `keystore.properties.example`。密钥、口令和更新签名私钥不得提交到 Git。APK 输出目录为 `src-tauri/gen/android/app/build/outputs/apk/<abi>/release/`。

## 项目结构

```text
felldl/
├── core/src/       # 下载引擎、协议、本地 HTTP API、MCP 与更新校验
├── cli/            # fdl 无界面客户端
├── mcp/            # stdio 到本地 API 的桥接程序
├── src-tauri/      # 桌面与 Android 壳层、平台集成
├── ui/             # React 19 + TypeScript + Vite
├── extension/      # Chrome / Edge MV3 扩展
├── scripts/        # Android 环境、构建与备用推送工具
├── releases/       # 可追溯的双语版本说明
└── .github/        # CI、发布工作流、规范与模板
```

## 验证与贡献

```bash
cargo fmt --all -- --check
cargo test --locked -p felldl-core --lib
cargo test --locked -p felldl-core --tests
cargo test --locked -p felldl-mcp
cargo test --locked -p felldl --lib
npm --prefix ui test
npm --prefix ui run build
```

桌面测试需满足平台构建依赖；被忽略的网络超时或手动测试不等同于已执行。当前 CI 的实际检查范围见 [ci.yml](.github/workflows/ci.yml)，每次发布的实测范围与未验证项记录在对应 Release，而不在 README 固定累加测试总数。

报告问题时请附应用版本、操作系统/架构、复现步骤、预期与实际行为，以及脱敏后的错误信息。提交代码前运行相关检查；新增行为与文档的中英文说明应保持一致。

### 开发模式与日志

设置页「开发者」分组可以打开开发模式：

- 日志写入应用数据目录下的 `logs/`，按天分文件，单文件超过 4 MB 自动换序号文件；默认保留 7 天，可调整。
- 开发模式关闭时只记录 warn 及以上级别与崩溃报告，避免普通使用占用磁盘。
- Rust 侧 panic 会额外写一份 `crash-<时间>-<pid>.log`，包含版本、系统、崩溃位置、backtrace 与最近日志。
- WebView 内的 JS 错误（未捕获异常、未处理的 Promise 拒绝）由前端上报，写入同一份日志。
- 「导出诊断包」生成一个纯文本文件（环境信息、最近日志、各日志与崩溃文件尾部），默认放在下载目录。
- 日志写盘前统一脱敏：token、密码、Cookie、Authorization 与链接中的账号密码会替换为 `***`。分享前仍建议自行检查。
- 时间统一使用 UTC。Android 上只能捕获 Rust 侧崩溃，Java 异常与系统强杀不会出现在崩溃报告里。

## 发布与安全边界

- 发布说明以 `releases/v<version>.md` 为仓库内事实来源，GitHub Release 使用同一份正文。
- 标题统一为 `Felldl v<version>`，中文与英文使用固定镜像章节。模板与完整检查清单见 [发布规范](.github/RELEASING.md) 和 [Release 模板](.github/RELEASE_TEMPLATE.md)。
- `update-manifest.json` 的 Ed25519 签名与文件摘要用于应用内更新校验；它不是对所有运行时风险的保证，也不代替 Apple/Windows 代码签名或 Android 安装证书。
- 更新下载在自动模式下支持镜像回退与续传，但第三方镜像的可用性不作保证。无法更新时，请从该版本 Release 手动下载。
- `version.json` 与签名清单保持同一已发布版本和 UTC 发布时间；仅整理文档不会重新签名产物、移动标签或修改历史发布时间。

## 许可

项目在 [Cargo workspace](Cargo.toml) 中声明采用 MIT 许可。
