# 版本记录 / Release history

[简体中文 README](../README.md) · [English README](../README.en.md) · [GitHub Releases](https://github.com/smcloudcat/felldl/releases) · [发布规范 / Release guide](../.github/RELEASING.md)

## 简体中文

每个版本使用一份中英双语 Markdown，标题统一为 `Felldl v<version>`；仓库文件与 GitHub Release 正文保持一致。日期使用 UTC，以 GitHub 实际 `published_at` 为准。

历史版本根据原发布说明整理，不代表本轮重新执行了旧版测试。下载范围以各版本的真实附件为准；未单独发布的版本号不补造 Release。文档整理不会移动标签、替换附件或更改原发布时间。

## English

Each version has one bilingual Markdown file titled `Felldl v<version>`. The repository file and GitHub Release body use the same content. Dates are in UTC and follow GitHub's actual `published_at`.

Historical entries are based on their original release notes, not new test runs. Available platforms follow the assets of each release; missing version numbers do not imply missing Release entries that should be invented. Documentation updates do not move tags, replace assets, or change original publication times.

## 版本索引 / Version index

| 版本 / Version | 日期 / Date (UTC) | 重点 / Highlights | 发布页 / Release |
| --- | --- | --- | --- |
| [v0.6.2](v0.6.2.md) | 2026-12-03 | 性能修复：刷盘不再阻塞下载、分片写入聚合、安卓滚动与侧栏合成层优化 / Performance: non-blocking flushes, batched segment writes, Android scroll and compositing fixes | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.6.2) |
| [v0.6.1](v0.6.1.md) | 2026-12-03 | 维护版：HLS/SFTP 续传补测、Android 交叉编译检查与真机验收 / Maintenance: HLS/SFTP resume coverage, Android cross-compile check and device acceptance | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.6.1) |
| [v0.6.0](v0.6.0.md) | 2026-12-03 | 自定义请求头、续传身份校验与限速覆盖远程协议 / Custom request headers, resume identity checks and remote-protocol rate limiting | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.6.0) |
| [v0.5.3](v0.5.3.md) | 2026-12-02 | DoH 自定义 DNS、开发模式与崩溃日志 / DoH custom DNS, developer mode and crash logs | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.5.3) |
| [v0.5.2](v0.5.2.md) | 2026-11-29 | 主题切页回退修复、界面精修 / Theme persistence fix and UI polish | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.5.2) |
| [v0.5.1](v0.5.1.md) | 2026-11-28 | 自动保存、Android 权限与 DHT 修复 / Autosave, Android permissions and DHT fixes | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.5.1) |
| [v0.5.0](v0.5.0.md) | 2026-11-28 | 更新镜像回退、薄荷绿与自定义强调色 / Update mirror fallback, mint theme and custom accents | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.5.0) |
| [v0.4.0](v0.4.0.md) | 2026-11-28 | macOS、Linux 与 fdl / macOS, Linux and fdl | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.4.0) |
| [v0.3.11](v0.3.11.md) | 2026-11-28 | MCP stdio 服务与本地 API / MCP stdio bridge and local API | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.11) |
| [v0.3.10](v0.3.10.md) | 2026-11-28 | 凭据保护、签名更新、引擎与列表改造 / Credential protection, signed updates, engine and list changes | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.10) |
| [v0.3.9](v0.3.9.md) | 2026-11-25 | 文件删除、下载镜像、Android 文件打开 / File deletion, download mirrors and Android file opening | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.9) |
| [v0.3.8](v0.3.8.md) | 2026-11-25 | 毛玻璃、自定义背景与应用内更新 / Glass appearance, custom backgrounds and in-app updates | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.8) |
| [v0.3.7](v0.3.7.md) | 2026-11-25 | 更新检查缓存与多源兜底 / Cached update checks and fallback sources | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.7) |
| [v0.3.6](v0.3.6.md) | 2026-11-25 | 设置页、状态栏与侧栏修复 / Settings, status bar and sidebar fixes | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.6) |
| [v0.3.5](v0.3.5.md) | 2026-11-25 | Android 平板布局 / Android tablet layout | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.5) |
| [v0.3.4](v0.3.4.md) | 2026-11-24 | 自定义 DNS、站点离线化与性能 / Custom DNS, offline sites and performance | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.4) |
| [v0.3.2](v0.3.2.md) | 2026-11-24 | 任务与持久化正确性修复 / Task and persistence correctness fixes | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.2) |
| [v0.3.1](v0.3.1.md) | 2026-11-24 | Cookie / Bearer 认证输入 / Cookie and Bearer authentication input | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.1) |
| [v0.3.0](v0.3.0.md) | 2026-11-24 | 下载分类、FTP/SFTP 与批量链接 / Categories, FTP/SFTP and batch links | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.3.0) |
| [v0.2.0](v0.2.0.md) | 2026-11-24 | 多镜像、网页抓取、HLS 与 BitTorrent / Mirrors, web resources, HLS and BitTorrent | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.2.0) |
| [v0.1.0](v0.1.0.md) | 2026-11-24 | Windows / Android 首版 / Initial Windows and Android release | [GitHub](https://github.com/smcloudcat/felldl/releases/tag/v0.1.0) |

## 维护规则 / Maintenance

- 新版本先从 [Release 模板 / Release template](../.github/RELEASE_TEMPLATE.md) 创建 `releases/v<version>.md`，完成双语内容与验证范围，再打标签。
- Create `releases/v<version>.md` from the template, complete both languages and verification scope, then tag the version.
- 发布工作流读取同名文件作为 Release 正文；本索引与两份 README 的导航应同步维护。
- The release workflow reads that file as the Release body. Keep this index and both README navigation entries aligned.
