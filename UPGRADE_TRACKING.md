# Felldl 升级建议实施跟踪

按《Felldl 全项目升级分析》的建议顺序推进。状态仅在实现及对应验证完成后更新。

## 1. 本地 API 来源与主机校验 — 已完成

- [x] 校验请求 `Host` 仅为 localhost、127.0.0.1 或 ::1。
- [x] 对带 `Origin` 的请求执行来源白名单；允许 Tauri、本地 Chrome/Firefox 扩展来源，拒绝普通网页来源。
- [x] 将 CORS 限定到受支持来源、HTTP 方法和必要请求头。
- [x] 回归覆盖非法 Host、外部网页 Origin、扩展 Origin、无 Origin 请求和扩展预检。
- [x] `cargo test -p felldl-core --test api_redaction --test mcp_http` 通过。
- [x] query Token 为兼容既有 MCP 客户端保留；MCP 配置示例继续使用它，需避免将地址复制到公开日志或历史记录。

## 2. 接通自定义请求头 — 已完成（本地回归）

- [x] API/UI/CLI 请求头输入、规范化与引擎控制头拒绝校验已接通；CLI `-H` 序列化为 API object 的测试通过。
- [x] 请求头进入加密凭据库，任务 JSON/API 脱敏，旧凭据迁移回归通过。
- [x] 探测、单流、分片和 Metalink 使用关闭自动跳转的客户端，逐跳按最初 scheme/host/有效端口重建凭据；保留 Range/If-Range。
- [x] 同源跳转保留请求头、跨端口跳转清除请求头/Referer、跳转次数上限测试通过；host/scheme 隔离由 origin 单测覆盖。
- [x] `credential_origin` 3 项集成测试通过，覆盖镜像、跨域跳转和 Metalink 获取带头但跨源文件不带头；核心 165 项及 CLI 15 项单测通过。

## 3. FTP/SFTP 续传身份校验 — 已完成（本地回归）

已实现 FTP SIZE/MDTM 与 SFTP size/mtime sidecar 核验；本地 `.part` 长度必须精确匹配旧进度。身份缺失、变化、文件缺失/截短或进度超远端大小时清零重下，完成前校验实际长度。

- FTP：本地服务覆盖有效 REST 续传、文件缺失/截短、远端身份变化、进度越界，并逐字节核对成品。
- SFTP：新增 `core/tests/sftp_transfer.rs`，用 russh 起最小 SSH/SFTP 服务（随机主机密钥 + 密码认证），验证下载成品逐字节一致、远端 size/mtime 写入 `.part.remote-meta`、读取按 offset 分块推进。
- 身份判定逻辑本身由 `remote::tests` 的 `resume_is_valid` / sidecar round-trip 单测覆盖。
- 新增 `sftp_pause_then_resume_seeks_from_breakpoint`：服务端每次读延迟 30ms，下到 128 KiB 后暂停，核对 `.part` 长度等于进度；恢复后断言后续读请求最小偏移 ≥ 断点、且存在恰好从断点开始的读取，成品逐字节一致——证明走的是 seek 续读而不是清空重下。

## 4. HLS 恢复与限速 — 已完成（本地回归）

HLS 已有分片 checkpoint、已完成分片证据核对及共享限速实现。`hls_resume` 两项暂停/恢复与多轮暂停回归、`hls_crypto` 两项解密/错误路径均通过，输出内容与源一致。

- 新增 `hls_checkpoint_discards_changed_playlist`：播放列表增删分片后，旧 checkpoint 的 `media_digest` 不匹配，进度归零重新下载。
- 新增 `hls_checkpoint_ignores_corrupt_file_and_missing_parts`：checkpoint JSON 损坏按「无进度」处理；分片文件缺失或内容被篡改时，对应证据被清除。
- 「跨进程恢复」走的就是从磁盘重建 checkpoint 的同一路径，由上述 reload 单测覆盖；未做真实双进程切换演练。

## 5. 跨协议全局限速 — 已完成

HTTP/HLS/FTP/SFTP 已接入同一 Engine 全局限速器，并复用 Runtime 任务限速器。

- FTP 本地集成测试验证两任务共享总预算、运行中解除限速、暂停中断预算等待。
- `http_and_ftp_share_global_budget`：HTTP 单流 + FTP 并发，各 256 KiB、全局 128 KiB/s，实测总耗时 ≥3s，两个成品逐字节一致，证明两种协议共用同一份预算而不是各跑各的。
- 新增 `core/tests/hls_limits.rs::hls_and_http_share_global_budget`：HLS（4×128 KiB 分片）+ HTTP 单流（256 KiB）并发，全局 128 KiB/s，总数据 768 KiB，实测耗时 ≥ 理论值 6s 的 80%，成品逐字节一致，补上 HLS 侧的总速率压测。
- SFTP 走同一 `global_limiter`/`task_limiter` 接线，端到端下载与暂停续传均已通过。

## 6. DoH 双栈解析 — 已完成

- [x] A 与 AAAA 并发查询并合并有效答案；任一地址族成功即可返回，TTL 取有效答案中的最短值。
- [x] 双栈、仅 A、仅 AAAA、单侧失败测试通过：`cargo test -p felldl-core dns::tests`。

## 7. 浏览器扩展站点权限 — 已完成（本地测试）

- [x] 网站 host 权限改为可选按需授权；未获授权或未列入精确域名白名单时保留浏览器原生下载，且不读取 Cookie 或转交任务。
- [x] 覆盖未授权、默认空白名单、成功转交、转交失败回退和子域名不匹配：`node --test extension/permissions.test.js`（5 项通过）。
- [ ] Chrome/Firefox 实际安装及权限交互仍需浏览器实测。

## 8. DASH 类型边界 — 已完成（下载实现另列范围）

- [x] `.mpd` 资源单独分类为 `dash`；整站下载跳过 HLS/DASH 清单，前端标示 DASH 暂不支持且不显示 HLS 下载操作。
- [x] HLS parser 明确拒绝 MPD，而不是误当作 HLS playlist。
- [x] 分类及拒绝路径测试已通过核心全量回归（165 项单测及集成测试）。
- [ ] DASH 下载实现不在本轮支持范围。

## 9. CI、SemVer 与依赖供应链 — 已完成（Android APK 打包未进 CI）

- CI/release workflow 的外部 Actions 已固定为经 `git ls-remote` 核对的 commit SHA，并保留原版本 tag 注释；workflow 默认权限为 `contents: read`，只有发布 draft 的 `publish` job 拥有 `contents: write`。
- CI 覆盖 core 全部集成测试（包括 MCP HTTP 与新增测试）、macOS 桌面 lib tests、扩展 Node 测试、PR 依赖审查，以及 Rust/npm 漏洞扫描。
- 新增 `android cross-check` 作业：在 ubuntu runner 上用预装 NDK + `cargo-ndk` 对 `aarch64-linux-android` 交叉编译检查 `felldl-core` 与 `felldl`（本地 Windows 上同命令已验证通过，CI 已实际跑通），拦住 ring/russh/librqbit 等依赖在 Android 目标上的编译回归。
- 真机验收（Lenovo TB371FC，Android 14 / SDK 34，arm64-v8a）已完成，debug 包走 `scripts/build-android.ps1 -Embed`（内嵌前端，版本 0.6.0 / versionCode 6000，APK 98 MB）：
  - 安装启动后界面正常渲染、无崩溃（`ResumedActivity=com.felldl.app/.MainActivity`，crash buffer 为空）。
  - 8 连接分段下载 5 MiB 到公共 `Download` 目录，设备端 `sha256sum` 与源一致；`stats` 显示 3 条任务。
  - 暂停（1.25 MiB / 5 MiB）→ 恢复后完成，成品 hash 仍与源一致。
  - 「安装未知应用」引导链路：点「去授权」打开的正是 `Settings$ManageAppExternalSourcesActivity` 且限定 Felldl；授权后重启应用不再弹引导，说明 JNI `canInstall` 返回值正确。
  - 同版本覆盖安装保留任务数据（`tasks:3` 仍在），versionCode/versionName 与 `tauri.properties` 一致。
  - 注意：debug 包用本机调试密钥签名，与其他机器/发布密钥签名的包互相覆盖安装会报 `INSTALL_FAILED_UPDATE_INCOMPATIBLE`，需先卸载或改用发布签名。
- 仍未覆盖：Gradle 打包 APK 未纳入 CI（`scripts/build-android.ps1` 目前是 Windows 本地脚本）；macOS 签名公证、商店发布流程未做。
- core 与桌面更新逻辑统一使用 SemVer precedence 比较，忽略 build metadata；稳定渠道 Atom 会跳过预发布条目继续查找稳定版本。core 相关严格 Clippy、167 项单测及集成测试通过；桌面更新相关测试 62 项通过、1 项外网测试忽略。
- 已修正 `cargo audit --locked` 无效参数，工作流使用 `cargo audit`。27 条 Actions 引用均为 40 位 SHA 并通过 GitHub API 与标签逐一比对。
- GitHub runner 已实际跑通：CI 在 Ubuntu/Windows/macOS 三平台全绿（[47032861413](https://github.com/smcloudcat/felldl/actions/runs/47032861413)）；发布工作流完成 Linux/macOS 构建并生成草稿、Windows/Android 本机构建后合并为 14 项资产（[46998501150](https://github.com/smcloudcat/felldl/actions/runs/46998501150)）。
- 后续补测（HLS 全局限速、SFTP 暂停续传）与新增 Android 交叉检查作业在 [47036251896](https://github.com/smcloudcat/felldl/actions/runs/47036251896) 全绿。
- 期间修复两处工作流缺陷：固定 SHA 的 `dtolnay/rust-toolchain` 需显式 `toolchain` 输入；`publish` 作业必须先 checkout 再下载产物，否则 `dist/` 被清理。
- 依赖审计在本版落地：hickory-dns 升到 0.26、curve25519-dalek 升到 5.1.0，清除 16 项 RUSTSEC 公告；`ringbuf` 0.4.8 由 librqbit-utp 传递锁定，修复版本 0.5.2 尚未被上游采纳，已在 `.cargo/audit.toml` 记录原因并写入发布说明。

## 10. 吞吐与渲染性能修复 — 已完成（本地实测）

用户反馈两处体感问题：桌面端大文件下载「前几秒很快、之后变慢，暂停再继续又能快几秒」，安卓端侧边栏展开与设置页点分类跳转掉帧。逐项定位如下。

### 10.1 桌面端：周期性刷盘把 tokio 工作线程占死

- **根因**：分片下载收尾阶段每 2s 调一次 `file.sync_data()` 做 checkpoint。这是同步阻塞调用（Windows 上即 `FlushFileBuffers`），却直接写在 async 任务里。慢盘上一次刷盘要几百毫秒到数秒，期间该 worker 线程被独占：8 个分片的网络读取全部停摆、mpsc 也不再消账，表现就是「越下越慢，暂停再继续又飞快几秒」。原实现还叠加了「无脏数据也刷」。
- **修复**：刷盘丢进 `spawn_blocking`；用 `dirty` 计数只在有新字节时刷；上一轮没跑完不排队（慢盘不叠加刷盘风暴）；每轮记录字节数与耗时到 debug 日志，便于用户现场排查；完成后在 rename 成成品之前等最后一批落盘。
- **实测对照**（本机 localhost Range 服务，48 MiB / 2 连接 / 每连接 4 MB/s，人为让一次刷盘耗时 1.2s 模拟慢盘）：

  | 实现 | 总耗时 | 速度 p10 | 曲线 |
  | --- | --- | --- | --- |
  | 同步刷盘（旧行为） | 8.05s | 0.32 MiB/s | 14.2 MiB 与 34.8 MiB 处两次速度归零，各卡约 1.2s |
  | 异步刷盘（新实现） | 7.47s | 6.96 MiB/s | 全程 7.0–7.3 MiB/s，无掉点 |
  | 正式实现复测 | 6.75s | 6.97 MiB/s | 同上 |

### 10.2 分片写入聚合

- 原来每收到一块（8–64 KiB）就 `pwrite` 一次并上报进度；现在攒到 256 KiB 再落盘（到分片末尾则立即落盘）。8 路并发时单次写入体积提升 4–8 倍，机械盘/慢 SSD 对「同一文件多偏移交替小写」最敏感，这一步直接降低随机写压力，也少掉大量 syscall 与 mpsc 往返。
- 语义保持不变：`cursor` 仍只表示「已落盘位置」，缓冲区字节不计进度；取消/出错直接丢弃缓冲区，续传会从 `cursor` 重拉该段，不会留空洞。
- 新增 `recorded_progress_is_backed_by_bytes_on_disk`：限速下载到中途暂停，逐分片比对 `.part` 实际内容与 `seg.done`，并校验各分片 done 之和等于任务进度；续传后整文件逐字节一致。

### 10.3 速度读数平滑

- `Task.speed` 原来是单个 500ms 窗口的瞬时值，多分片批量到账加 tick 漂移，读数会出现 `30 → 4 → 28 MB/s` 的锯齿，用户就是在这样的数字里判断「变慢了」。改为指数平滑（旧值 0.6 / 新值 0.4），趋势跟得上、读数不再乱跳。

### 10.4 安卓：侧边栏展开与设置跳转掉帧

- **根因一（JS）**：设置页的滚动监听每个 `scroll` 事件都跑一遍 `document.getElementById` × 分组数 加 `getBoundingClientRect()`（反复强制同步布局），之后**无条件** `setActiveGroup(cur)`——分组没变也照样让整个设置页（几十张卡片）重渲染。平滑滚动 60Hz 就是每秒 60 次整页重渲染。
- **修复一**：`requestAnimationFrame` 合并到每帧最多一次、元素引用缓存、值没变就不 `setState`；判定规则抽成 `src/scrollSpy.ts` 并加 4 项单测（`tests/scrollSpy.test.ts`）；`jumpTo` 先记账再滚动，避免高亮被滚动回滚。
- **根因二（合成层）**：`.sidebar`、`.sidebar-scrim`、`.settings-nav` 都带 `backdrop-filter`。侧栏是 fixed + `translateX` 位移，动画每帧重算背景模糊；遮罩是全屏模糊叠加淡入；设置导航条是 sticky，整页平滑滚动时每帧重算。这三处是 Android WebView 上最贵的写法（项目里 `.overlay` 早已因此改成纯色遮罩）。
- **修复二**：`@media (max-width: 820px), (pointer: coarse)` 下关掉这三处模糊，并把 `.settings-nav` 底色压到 94% 不透明保证可读；侧栏在展开时提升为独立合成层（`will-change: transform`），收起时释放。
- **测量（模拟器 sdk_gphone64_x86_64，Android 15）**：用 WebView CDP 采样 rAF 帧间隔与 `Performance` 指标。设置页连点两次分类跳转，新逻辑 `LayoutCount +10 / RecalcStyleCount +45 / LayoutDuration 4.2ms`；临时回退旧逻辑同场景为 `+17 / +90 / 34ms`。侧边栏展开 900ms 内 59 帧、p95 21.1ms、无超过 24ms 的帧。
- **测量局限**：模拟器上其他应用会抢占前台，导致 WebView 进入 hidden、rAF 停摆，帧间隔数据不稳定，只能作为方向性参考；真机（Lenovo TB371FC）本次未连接，掉帧改善需要用户在真机上确认。
- **随 v0.6.2 发布**：`versionCode=6002`，六个平台产物齐全，`update-manifest.json` 签名后作为第 14 项资产上传并取回验签通过，`version.json` 与仓库根清单同提交推送、线上取回验签一致。本版未在真机或真实慢盘上复测，性能结论仍限于本机回环与模拟器测量。

## 记录规则

每项逐步实施。完成后将对应状态改为“已完成”，并简述实现和验证；无法在当前环境完成的项目标记“部分完成/待实测”，写明剩余工作。不要将静态检查或模拟器构建表述为真机验证。
