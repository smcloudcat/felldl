# Felldl 发布规范 / Releasing

[简体中文](#zh-cn) | [English](#en)

<a id="zh-cn"></a>
## 简体中文

### 1. 发布约定

- 发布标题固定为 `Felldl vX.Y.Z`，预发布保留实际后缀，例如 `Felldl vX.Y.Z-rc.1`；不添加营销副标题。
- 每个版本只有一份中英双语正文：中文在前、英文随后，使用显式 `zh-cn`、`en`、`assets` 锚点；资产表由两种语言共享。
- 从 [RELEASE_TEMPLATE.md](RELEASE_TEMPLATE.md) 复制为 `releases/vX.Y.Z.md`，替换全部 `{{...}}`，删除编写提示与无关项目；正式正文不得留占位符。
- 固定章节为版本摘要、变更内容、下载与安装、升级与兼容性、校验与已知限制；英文保持对应结构和同等信息。
- 摘要解释本版给用户带来的变化；变更写影响、适用平台及必要操作，不写开发日记、不直接复制提交日志。仅在需要时增加新增、修复、改进、安全分类。
- 发布日期写实际 UTC 日期 `YYYY-MM-DD`，提供真实 Release 链接；资产表只链接该版本已上传、核实过的文件，不猜测不存在的产物。
- 验证状态必须有本版证据；未测、失败、受限分别注明。构建成功不等于运行或升级验证通过，没有收到反馈不等于“无已知问题”。
- 仅调整文档或已发布 Release 正文，不增加应用版本、不重新打包、不移动或重建已有 tag；更正事实时保留原有下载资产与签名材料。

### 2. 版本与发布前门禁

1. 稳定版使用递增 `X.Y.Z`；预发布使用合法 SemVer 后缀，tag 一律带 `v`。确认 tag 尚不存在且目标提交正确。
2. 对齐 `Cargo.toml` 的 workspace 版本、`Cargo.lock` 中四个 `felldl*` workspace 包版本、`src-tauri/tauri.conf.json`、`ui/package.json` 以及 `ui/package-lock.json` 的顶层和根包版本；不改依赖自身的独立版本。
3. `version.json` 与仓库根 `update-manifest.json` 是已公开版本指针，不是构建配置；在新版本发布与签名完成前保持上一正式版本，候选文件放在本地暂存目录。
4. Android 的 `minor`、`patch` 必须小于 1000，`versionCode = major * 1000000 + minor * 1000 + patch`；还须满足 Android 取值范围并高于受支持旧包。
5. 相同三元组的 `rc`、`beta` 和正式版会得到相同 Android versionCode。要分发预发布，先单独设计、实现并验证版本码及升级策略，不能承诺同号预发布无缝升级到正式版。
6. 更新版本比较按 SemVer 2.0.0 处理稳定版、预发布与 build metadata，并允许可选 `v` 前缀；不合法版本一律保守拒绝为“无更新”。GitHub 检测仍会排除预发布；预发布标记为 prerelease、不设稳定 latest、不改稳定更新指针。独立更新渠道另行实现和验证。
7. 确认工作区改动归属、依赖锁文件与构建环境，按本版改动执行测试和平台冒烟，记录实际范围、未测范围、结果及 CI 链接，不累计历史测试总数充当本版证据。

以下命令从仓库根目录运行；按目标平台和依赖条件选择执行，`ignored` 测试不得记作已通过。

```bash
cargo fmt --all -- --check
cargo test --locked -p felldl-core
cargo test --locked -p felldl-mcp
cargo test --locked -p felldl --lib
npm --prefix ui ci
npm --prefix ui test
npm --prefix ui run build
```

### 3. 先提交说明，再打 tag

1. 在 `releases/vX.Y.Z.md` 写完本版正式双语说明；核查两种语言事实一致、安装建议正确、链接和文件名匹配预定资产，发布后再以实际资产及 UTC 日期复核。
2. 将版本修改、锁文件和说明一起纳入 Git；检查差异与敏感材料后正常 commit、push，再创建并推送指向该提交的 `vX.Y.Z` tag。共享远端操作按维护者授权执行。
3. `.github/workflows/release.yml` 按目标 tag 检出源码，统一设置 `name: Felldl ${{ env.TAG }}`、`body_path: releases/${{ env.TAG }}.md`，并检查说明存在且没有占位符。
4. 两个上传步骤均维护同一个草稿 Release；仅推送 tag 或工作流启动不代表发布完成，必须继续完成本机资产、签名清单与公开后验收。
5. 历史 tag 可能没有新规范下的说明或工作流。重新构建旧版本须单独审核兼容流程及目标 ref，不能回写、移动旧 tag，也不能假定它自动获得新流程。

### 4. 本机与 CI 构建

Windows 在本机生成便携主程序、fdl 与独立 MCP。先构建前端，再运行以下 Git Bash 示例；Tauri CLI 负责生产资源内嵌，不用未启用 `custom-protocol` 的裸桌面构建替代。

```bash
./ui/node_modules/.bin/tauri build --no-bundle
cargo build --release --locked -p felldl-cli -p felldl-mcp
```

分别取 `target/release/felldl.exe`、`fdl.exe`、`felldl-mcp.exe`，按模板重命名为 Windows 三项资产。`Felldl-X.Y.Z-win-x64.exe` 是 portable，不是 installer；Windows 运行需要 WebView2。
Android 使用仓库脚本分别构建两个 ABI，先按 `scripts/setup-android.ps1` 配好 SDK/NDK/JDK，并提供受控的既有发行签名配置；以下为 PowerShell 命令。

```powershell
./scripts/build-android.ps1 -Release -Abi arm64
./scripts/build-android.ps1 -Release -Abi x86_64
```

脚本会生成版本属性；分别保留各 ABI 的 APK 再按模板命名。不能跳过版本生成直接用零散 Gradle 命令替代；脚本提示“版本未核对”时仍需人工补验。
macOS arm64/x64 的 DMG、fdl 及 Linux x64 的 AppImage、deb、fdl 由 `release.yml` 构建上传草稿；它不负责 Windows、Android、MCP 或扩展 ZIP。
扩展不需要编译，把目标 tag 的整个 `extension/` 目录打入 ZIP，保留这一层目录且不夹带本机文件；例如先建暂存目录，再用 `git archive --format=zip --output=dist/Felldl-X.Y.Z-extension.zip vX.Y.Z extension/`。
构建目标或配置声明不是最低系统兼容性实测。macOS 当前未做 Developer ID 签名或公证；更新清单签名不等于操作系统代码签名。

### 5. 资产核验与离线签名

完整标准资产名称见 [模板资产表](RELEASE_TEMPLATE.md#assets)：7 个主应用文件、4 个 fdl、1 个 MCP、1 个扩展 ZIP、1 个 `update-manifest.json`，共 14 项，不计 GitHub 自动源码归档。
先上传并核对前 13 项（最终签名清单除外），等待全部构建完成；从真实 Release 资产逐项取得文件，验证实际文件名、字节大小、SHA256、可下载性及对应构建来源。
对两个 APK 用 Android build-tools 的 `aapt2 dump badging <APK>` 核对包名、ABI、versionName、versionCode，用 `apksigner verify --verbose --print-certs <APK>` 验证签名，并与旧发行包证书指纹比对；不能只相信构建日志或同名文件。
在公开前确认本版实测范围及限制已写入双语正文。将草稿公开后读取 GitHub 实际 `published_at`（UTC ISO 8601，例如 `YYYY-MM-DDTHH:MM:SSZ`）；若跨日，修正正文日期与源码说明，不移动 tag。
仅在公开且真实下载 URL 可确认后生成 payload；它只含以下 6 个主应用更新项，不包含 deb、fdl、MCP、扩展或清单自身。

<a id="manifest-mapping"></a>
| platform | arch | 对应文件 / File |
| --- | --- | --- |
| windows | x86_64 | `Felldl-X.Y.Z-win-x64.exe` |
| macos | aarch64 | `Felldl-X.Y.Z-macos-arm64.dmg` |
| macos | x86_64 | `Felldl-X.Y.Z-macos-x64.dmg` |
| linux | x86_64 | `Felldl-X.Y.Z-linux-x64.AppImage` |
| android | aarch64 | `Felldl-X.Y.Z-android-arm64.apk` |
| android | x86_64 | `Felldl-X.Y.Z-android-x86_64.apk` |

手工编写 `payload.json`：顶层为 `version`、`published_at`、`artifacts`；每项填写 `platform`、`arch`、`version`、`url`、`size`、`sha256`，Android 另填包内真实 `version_code`。
所有项的 `version` 与顶层一致且不带 tag 前缀 `v`；`size` 为实际字节整数，`sha256` 为实际文件的 64 位小写十六进制摘要。`published_at` 取刚读取的真实值，不用构建时间。
URL 必须是对应固定 tag 的真实 HTTPS Release 下载地址，例如 `https://github.com/smcloudcat/felldl/releases/download/vX.Y.Z/Felldl-X.Y.Z-win-x64.exe`；禁止 `untagged` 草稿地址、latest 跳转、镜像或本机路径。
签名前准备依赖并构建仓库内工具；断网后用既有发行私钥签名和验签，私钥路径通过受控的 `FELLDL_UPDATE_SIGNING_KEY` 环境变量提供，候选输出留在暂存目录。

```bash
cargo build --locked -p felldl-core --example update-sign
cargo run --offline --locked -p felldl-core --example update-sign -- hash --in dist/Felldl-X.Y.Z-win-x64.exe
cargo run --offline --locked -p felldl-core --example update-sign -- sign --key "$FELLDL_UPDATE_SIGNING_KEY" --in dist/payload.json --out dist/update-manifest.json
cargo run --offline --locked -p felldl-core --example update-sign -- verify --in dist/update-manifest.json
```

对每个真实资产重复摘要核验。工具按结构体字段顺序规范化 JSON 并生成 Ed25519 签名；`verify` 只验证清单签名，不替代六项文件摘要、APK 证书或运行验证。
使用已有发行密钥，不为每次发布重新 `gen`；轮换必须另有旧客户端信任过渡方案。私钥、Android 密钥库、口令及 token 不入库、不写正文、不回显、不上传到 Release。
`dist/` 被忽略，只能作为暂存目录；不依赖其中未入库的一次性脚本（包括 `dist/create-payload.py`）。上述工具与手工 payload 字段定义才是可复用流程。

### 6. 推进更新指针与最终验收

1. 上传已验签的 `dist/update-manifest.json` 为第 14 项资产，再下载回验签，核对六项摘要与大小确实匹配已公开文件；签名后不再修改 payload 或替换同名二进制。
2. 对稳定版，将同一份已验签清单复制到仓库根 `update-manifest.json`；更新 `version.json` 的版本、Release 链接、UTC `published_at` 和面向用户的摘要，两文件同一提交推送。
3. 两文件的 `version`、`published_at` 必须严格一致，且后者与 Release 一致；这是发布元数据约定，不是“时间不一致就不提示更新”的代码条件，判新依赖版本比较。
4. 检查 Release `draft=false`、稳定/预发布标志、准确标题与正文、14 项资产及摘要；仅目标稳定版本按政策成为 latest，不能把所有历史版本或预发布都设为 latest。
5. 从应用实际配置的 GitHub/CDN 来源读取 `version.json` 和清单，确认均返回新版本并验签；缓存仍旧时继续排查，不以源仓库已提交冒充 CDN 已同步。
6. 验证受支持旧版到新版的更新链路与 Android 覆盖安装，记录尚未实测的平台；检查最终提交的 CI、所有发布构建及真实下载链接，再宣布发布完成。
7. 若公开后发现缺陷，停止推进更新指针并说明影响，按授权采取修正或新版本发布；不偷偷替换已签名资产、不重用旧 tag、不用 `reset --hard` 处理远端或本地分歧。

正常推送优先使用 Git。`scripts/push_via_api.py` 仅为网络受限时的备用：它将最后一次 commit 的 patch 应用到远端当前 tree，不是全量 `git push`，也不推 tag；使用前核对远端 baseline tree、本地父提交及并发变更，之后复核最终 tree，不能当作自动解决分歧的办法。
维护时同步检查 `README.md`、`README.en.md`、`releases/README.md`、`.github` 模板及 `.workbuddy/memory/MEMORY.md` 规则；遵守实际跟踪边界，不把本机绝对路径、过时最低 Rust 承诺或日记式历史测试记录重新写进 README。

<a id="en"></a>
## English

### 1. Release contract

- Use exactly `Felldl vX.Y.Z`, retaining any actual prerelease suffix such as `-rc.1`; do not append a marketing subtitle.
- Maintain one bilingual body per version: Chinese first, English second, explicit `zh-cn`, `en` and `assets` anchors, and one shared assets table.
- Copy [RELEASE_TEMPLATE.md](RELEASE_TEMPLATE.md) to `releases/vX.Y.Z.md`. Replace every `{{...}}`, remove editing instructions and irrelevant entries, and preserve matching facts in both languages.
- Keep the five sections: Summary, Changes, Downloads & installation, Upgrade & compatibility, and Verification & known limitations.
- Explain user impact, affected platforms and necessary actions. Do not publish a development diary or paste a commit log; add Added/Fixed/Improved/Security categories only when useful.
- Use the actual UTC publication date (`YYYY-MM-DD`), the real Release link, and verified download links for that exact version.
- Verification claims need evidence from this release. Distinguish untested, failed and limited coverage; a successful build is not a runtime or upgrade test, and no reports do not prove “no known issues.”
- Documentation-only or Release-body corrections do not bump versions, rebuild packages, or move/recreate existing tags; preserve released assets and signatures.

### 2. Version and preflight gates

1. Use an increasing `X.Y.Z` for stable releases and valid SemVer suffixes for prereleases; prefix tags with `v` and verify the target commit and tag availability.
2. Align the workspace version in `Cargo.toml`, the four workspace package entries in `Cargo.lock`, `src-tauri/tauri.conf.json`, `ui/package.json`, and both root version fields in `ui/package-lock.json`. Dependency versions remain independent.
3. Root `version.json` and `update-manifest.json` point to the published version, not the candidate build. Keep the previous stable values until publication and signing are complete.
4. Android requires `minor, patch < 1000` and `versionCode = major * 1000000 + minor * 1000 + patch`, within Android limits and above supported previous packages.
5. Prereleases sharing the same numeric triplet collide in this encoding. Define, implement and test a separate version-code/upgrade strategy before distributing them; do not promise a seamless same-triplet prerelease-to-stable upgrade.
6. Update comparison follows SemVer 2.0.0 for stable versions, prereleases and build metadata, accepts an optional `v` prefix, and conservatively rejects invalid versions as “no update.” GitHub detection still excludes prereleases. Mark them as prereleases, never make them stable latest, and leave stable update pointers unchanged until a separate channel exists and is verified.
7. Review working-tree ownership, locked dependencies and build prerequisites. Run relevant tests and platform smoke checks; record actual scope, exclusions, outcomes and CI links rather than historical test totals.

Run commands from the repository root. The Chinese section lists the baseline Rust/UI checks; execute those supported by the host and dependencies, and never count ignored tests as passes.

### 3. Commit notes before tagging

1. Finish `releases/vX.Y.Z.md`, reconcile both languages, and check installation advice and planned filenames; verify actual assets and UTC date again after publication.
2. Commit version changes, lockfiles and notes together, review the diff for secrets, push normally, then create and push `vX.Y.Z` at that commit. Obtain the required authorization for shared remote actions.
3. `release.yml` checks out the target tag, sets `name: Felldl ${{ env.TAG }}` and `body_path: releases/${{ env.TAG }}.md`, and rejects missing notes or unresolved placeholders.
4. Both upload steps target one draft Release. A pushed tag or a started workflow is not a completed release.
5. Old tags may not contain these notes or workflow changes. Audit a separate compatibility procedure for historical rebuilds; do not move old tags or assume they inherit the new workflow.

### 4. Build locally and in CI

- On Windows, build the UI, run `./ui/node_modules/.bin/tauri build --no-bundle`, then `cargo build --release --locked -p felldl-cli -p felldl-mcp` in Git Bash.
- Rename `target/release/felldl.exe`, `fdl.exe` and `felldl-mcp.exe` to the three Windows names in the template. Tauri CLI embeds production resources; a raw desktop build without `custom-protocol` is not equivalent.
- `Felldl-X.Y.Z-win-x64.exe` is portable, not an installer. Windows requires WebView2.
- Configure SDK/NDK/JDK using `scripts/setup-android.ps1` and controlled existing signing credentials. Run `./scripts/build-android.ps1 -Release -Abi arm64` and `./scripts/build-android.ps1 -Release -Abi x86_64` in PowerShell; retain and rename each APK separately.
- The Android script generates version properties. Do not replace it with incomplete Gradle commands; manually complete version inspection if the script reports it was skipped.
- `release.yml` uploads macOS arm64/x64 DMG + fdl and Linux x64 AppImage/deb + fdl to the draft. It does not build Windows, Android, MCP or the extension ZIP.
- Archive the tagged `extension/` directory, preserving its root folder and excluding local extras; no extension compilation is needed. A reproducible example is the `git archive` command above.
- Build targets/configured minimums do not prove runtime compatibility. Current macOS packages lack Developer ID signing and notarization; manifest signing is not OS code signing.

### 5. Verify assets and sign offline

The [template assets table](RELEASE_TEMPLATE.md#assets) defines 14 files: seven main-app packages, four fdl binaries, one MCP binary, one extension ZIP and one manifest. GitHub-generated source archives do not count.
Upload and inspect the first 13 files before the manifest. Wait for every build, retrieve the real Release assets, and check filenames, byte sizes, SHA256 values, availability and build provenance.
Inspect each APK with Android build-tools: `aapt2 dump badging <APK>` for package/ABI/versionName/versionCode, and `apksigner verify --verbose --print-certs <APK>` for valid signatures and certificate fingerprints matching the previous release. Logs and filenames alone are insufficient.
Before publication, document actual verification coverage and limitations in both languages. Publish the draft and read GitHub's real UTC ISO 8601 `published_at`; correct the notes date if publication crosses midnight, without moving the tag.
After public fixed download URLs are available, create a payload containing exactly the six main-app entries in the [platform mapping](#manifest-mapping). Exclude deb, fdl, MCP, the extension and the manifest itself.

- Top-level fields: `version`, `published_at`, `artifacts`. Each artifact requires `platform`, `arch`, `version`, `url`, `size`, `sha256`; Android also requires the actual APK `version_code`.
- Every artifact version equals the top-level version without `v`. Size is the actual integer byte count; SHA256 is the actual 64-character lowercase hex digest. Use the Release publication timestamp, not build time.
- Use verified HTTPS downloads pinned to the tag, such as `https://github.com/smcloudcat/felldl/releases/download/vX.Y.Z/Felldl-X.Y.Z-win-x64.exe`. Reject `untagged`, latest redirects, mirrors and local paths.
- Prepare dependencies and build `update-sign` before going offline. The commands above use the controlled `FELLDL_UPDATE_SIGNING_KEY` path to sign and verify `dist/update-manifest.json` with the existing release key.
- Hash every actual asset. The tool canonicalizes the payload and signs it with Ed25519; successful manifest verification does not verify downloaded bytes, APK certificates or application behavior.
- Never regenerate keys for each release. Key rotation needs an explicit old-client trust transition. Keep signing keys, Android keystores, passwords and tokens private, out of Git, Release bodies, assets and logs.
- `dist/` is ignored staging space. Untracked helpers such as `dist/create-payload.py` are not public dependencies; use the committed Rust tool and the manual payload specification.

### 6. Update pointers and accept the release

1. Upload the verified manifest as asset 14; download it again, verify the signature, and check all six hashes/sizes against published bytes. Do not edit the signed payload or replace same-name binaries afterward.
2. For stable releases, copy that identical manifest to the repository root and update `version.json` with the version, Release URL, UTC timestamp and user-facing summary. Commit and push both files together.
3. Their `version` and `published_at` must match exactly, with the timestamp matching the Release. This is a metadata contract, not a timestamp-based update-detection condition; newer-version decisions use version comparison.
4. Confirm `draft=false`, correct prerelease/latest status, the exact title/body, all 14 assets and their digests. Only the intended stable version becomes latest under policy; never mark every historical release or a prerelease as stable latest.
5. Fetch pointers and manifests from the application's actual GitHub/CDN sources. Confirm the new version is served and verifies; a source commit does not prove CDN propagation.
6. Exercise supported old-to-new updates and Android replacement installation, identify untested platforms, and review final-commit CI, every release build and real download links before declaring completion.
7. If a public defect appears, stop advancing update pointers, state the impact, and use an authorized correction/new-version process. Do not silently replace signed assets, reuse tags, or use `reset --hard` to hide divergence.

Prefer normal Git pushes. `scripts/push_via_api.py` is a network fallback applying only the last commit's patch to the current remote tree, not a complete push or a tag push. Check the remote baseline tree, local parent and concurrent changes before use, and verify the final tree afterward.
Keep `README.md`, `README.en.md`, `releases/README.md`, `.github` templates and `.workbuddy/memory/MEMORY.md` rules aligned within their tracking boundaries. Do not restore local absolute paths, obsolete minimum-Rust promises, or diary-style historical test records to the READMEs.
