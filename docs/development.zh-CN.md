# 开发指南

以下命令在仓库根目录执行。未加 `mise exec --` 的命令假定已激活 mise。

## 系统依赖

编译 Airhand 的 libaom 需要 CMake，x86_64 目标还需要 NASM 或 Yasm。Linux 构建需要 PipeWire 和 GStreamer 开发文件。Debian/Ubuntu 可安装 `cmake nasm libxkbcommon-x11-dev libxcb1-dev libpipewire-0.3-dev libspa-0.2-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev pkg-config libclang-dev`。实验性的 `cargo run --locked --features gpu-video` 还需要 `libmpv-dev`，并会自动选择 OpenGL 后端。
Linux 运行时可安装 `gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav`，以提供视频转换、码流解析与 VA-API/libav 解码插件。
Linux Controller 只会在真实 GPU 适配器上启用 libmpv 外部纹理路径。Xvfb 常见的 llvmpipe/softpipe/lavapipe 等软件光栅器会自动回退 CPU 解码，避免建立表面后只显示黑屏；`PLICO_VIDEO_ALLOW_SOFTWARE_GPU=1` 仅用于开发诊断，不建议日常运行。

Windows 和 macOS 开发机需要 GStreamer 1.22 以上的运行包和开发包。打包使用 `mise exec -- anvix build :gst-runtime :gst-devel` 输出的 1.26.10 官方安装包。安装后将 `GSTREAMER_ROOT` 指向 SDK 根目录（macOS 为 `/Library/Frameworks/GStreamer.framework/Versions/1.0`，Windows 选择 MSVC x86_64），将其 `bin` 加入 PATH，`lib/pkgconfig` 加入 PKG_CONFIG_PATH。Windows 打包还需要 `python -m pip install pefile==2024.8.26`。CI 自动准备这些依赖。

## 运行

安装 Git、Rust 和 [mise](https://mise.jdx.dev/) 后，在仓库根目录执行：

```bash
mise trust
mise install
mise exec -- anvix run --debug :plico-airhand
```

首次构建会下载 Plico `v0.10.1`（锁定提交 `6fc5785f`）的源码与 Rust 依赖。项目保留两个本地补丁，`vendor/plico-wgpu` 在创建 GLES 实例时传入窗口显示句柄，`vendor/plico-video` 作为可选的 `plico-live-mpv` 提供 Linux mpv 实时码流输入。

## Airhand 依赖

激活 mise 后可直接执行以下命令。Anvix 默认构建 release 版本，日常开发用 `--debug`。

```bash
anvix build --debug :plico-airhand
anvix test --debug
anvix run --debug :plico-airhand -- --background
anvix build --release :plico-airhand
```

`BUILD.ts` 通过 `cargoWorkspace` 统一启用 `--locked` 和 `externalSources`。Anvix 按 `WORKSPACE.ts` 中固定的 v0.5.4 提交（`737a54ed`）从 [官方 Airhand](https://github.com/sqlpxc/airhand) 拉取源码，应用 `patches/airhand-native-frontend.patch` 和 `patches/airhand-windows-identity.patch`，再把源码准备到 `.anvix/external/by-name/airhand`。无需单独拉取依赖或维护 fork。

单独使用 Cargo 或 rust-analyzer 前，可执行 `anvix fetch airhand` 准备路径依赖。切换分支或修改补丁后重新执行该命令，或直接用 Anvix 构建。请在 `patches/` 中维护改动。

升级 Airhand 时，修改 `WORKSPACE.ts` 中的完整提交哈希，按需调整补丁，执行 `anvix fetch airhand` 和 `cargo check` 更新锁文件，再执行 `anvix build --debug :plico-airhand` 和 `anvix test --debug`。一并提交补丁和有变化的锁文件。中继和远端客户端须使用兼容的 Airhand 协议版本。

## 中继与后台运行

默认使用官方中继地址和证书指纹。也可以改用支持 v10 的自建服务器：

```bash
AIRHAND_SERVER=relay.example.com:4433 \
AIRHAND_SERVER_FP='服务器证书指纹' \
anvix run --debug :plico-airhand
```

上面的环境变量是构建时默认值（与 Tauri 版一致）。日常切换服务器可编辑设置页显示的 `config.toml` 中的 `server` 和 `server_fp`，重启后 Host 与 Controller 会一起使用新配置。Plico 只显示主中继的设备。不同中继上的相同控制码各自保存重连凭证。

关闭主窗口时，Airhand 会在系统托盘可用的情况下切回 Host 并继续运行；如果控制端仍有活动连接，会先询问是否断开，取消不会隐藏窗口或中断会话。从托盘选择“打开 Airhand”即可恢复。Linux 桌面没有 StatusNotifier/AppIndicator 宿主时会自动禁用关闭到托盘，此时关闭窗口仍会正常退出，不会把进程藏在后台。

Linux 可在“设置与关于”中开启登录时自动启动。Airhand 会创建 `~/.config/autostart/app.airhand.plico.desktop`（或 `$XDG_CONFIG_HOME` 对应路径），以 `--background` 启动后只保留托盘与 Host，不弹出主窗口；关闭时只删除这个由 Plico 版拥有的启动项。普通重复启动仍会恢复已有窗口，后台自启动激活则保持隐藏。macOS 使用系统“登录项”，如果系统要求额外允许，设置页会给出对应状态和入口。

也可以手动使用同样的后台启动方式：

```bash
anvix run --debug :plico-airhand -- --background
```

自动化或演示时可在启动后直接连接：

```bash
AIRHAND_CONNECT_CODE=608820 AIRHAND_PAIRING=469971 anvix run --debug :plico-airhand
```

## 视频与输入

在远程桌面的「画质设置 → 编码」中选择 **AV1 4:4:4** 可启用真彩模式。两端均支持时按钮才可用。GStreamer 通过 dav1d 或 aom 软件解码 AV1 High，强制保留 8 位 Y444，再转为 RGBA。插件不可用时由内置 libaom 兜底。该模式仅在手动选择或恢复已保存的选择时启用。

控制端优先使用已保存的编码，自动选择顺序是 AV1、H.265、H.264。各平台都通过 `appsrc → parser → decoder → videoconvert → appsink` 接收逐包码流，再将 RGBA 上传到 wgpu。

| 控制端 | H.264 / H.265 硬解 | AV1 硬解 |
| --- | --- | --- |
| Linux | VA-API、NVDEC | VA-API、NVDEC |
| Windows | D3D11、D3D12 | D3D11、D3D12 |
| macOS | VideoToolbox（`vtdec_hw`） | 1.26.10 的 applemedia 未提供 AV1，使用 dav1d |

实际路径取决于插件和设备。硬件解码失败或超时后切换 GStreamer 软件解码，关键帧会立即重试，差分帧会等待下一关键帧。H.264 还有 OpenH264 兜底。设置 `PLICO_VIDEO_DEBUG=1` 查看首帧实际使用的插件。

本地“适应/100%”不会改写用户保存的画质：适应模式只对本次会话临时采用更严格的显示区域上限，100% 模式解除该临时上限。

麦克风功能与 Tauri 版使用同一协议。控制端会根据远端报告的虚拟麦克风能力显示开关和驱动状态。

Linux Host 会按会话类型选择后端。X11 使用 MIT-SHM/XTest，Wayland 使用 xdg-desktop-portal 的 RemoteDesktop/ScreenCast 接口与 PipeWire。首次连接时，在被控端的系统窗口选择显示器并允许共享与控制。如果系统授予持久授权，后续连接会复用它。被控端锁屏时需在本机解锁后重连。

Plico 的窗口句柄扩展现已用于隐藏系统光标，远端光标由渲染层按协议形状、热点和显示比例实时绘制；画质面板中的“本地光标”与 Tauri 版一样是所有会话共用并持久化的本机偏好。远端隐藏光标或用户手动锁定鼠标时发送相对移动；按着鼠标键时将远端最新可见性和本地生效状态分开，松开最后一个键才结算短暂出现的光标，避免游戏转视角时在相对/绝对坐标间抖动。X11、Windows、macOS 上临近远程画面边缘时会把本机指针无感回中，合成移动不会发给远端，因此连续转向不再停在窗口边缘。可用工具栏、`Ctrl + Alt + Shift + M` 或长按 `Esc` 解除；720px 窄窗口隐藏工具栏按钮但保留快捷键。

默认解码路径直接使用上游 `plico-video` 的 `LiveFrameQueue` 按音画同步时钟安排显示，最多等待四帧。队列满时保留最早要显示的一帧和最新画面。显示线程唤醒较晚时只展示已经到期的最新帧，继续保留未来帧。该队列只接收解码后的图像，压缩码流和关键帧恢复仍由 Airhand 会话处理。

## 打包与发布

本地与 CI 统一通过 `mise.toml` 固定 Anvix 0.4.0。打包需要 Python 3.11+。在仓库根目录执行以下命令。

Windows 安装 NSIS 并将 `makensis` 加入 PATH 后，也可以使用 PowerShell 脚本打包。

```powershell
.\packaging\windows\build-installer.ps1
```

脚本会构建 MSVC release 可执行文件，输出安装包和 ZIP 到 `dist\windows`。安装器原地升级前会停止服务并等待旧进程退出，安装后注册 SYSTEM 服务；卸载时移除服务、开机启动项、配置文件和开始菜单入口。

```bash
# Linux
mise exec -- anvix package :installer :appimage
# Windows
mise exec -- anvix package :installer :portable
# macOS
mise exec -- anvix package :installer
```

Anvix 从 Cargo.toml 读取版本，将产物和 SHA-256 校验文件导出到 `dist/`。推送 `ci/macos/*` 分支可单独测试两种 macOS 架构。推送与 Cargo 版本对应的 `macos-vX.Y.Z` 标签会构建并发布两份内含 Airhand.app 的 DMG 和 SHA256SUMS。

| 平台 | 架构 | 产物与要求 |
| --- | --- | --- |
| Linux | x86_64、aarch64 | .deb 和 AppImage 共用系统 GStreamer，AppImage 用户需自行安装依赖 |
| Windows | x86_64 MSVC | NSIS 安装包和 ZIP 均内置 GStreamer，需要 VC++ 运行库。安装包可选安装范围，ZIP 不安装服务 |
| macOS | Apple Silicon、Intel | 每种架构一个 DMG，应用内置 GStreamer。使用 macOS SDK 和 hdiutil，保留上游隐私说明和权限，应用仅做 ad-hoc 签名 |

Windows 首次安装时可选择安装范围，主程序均为 `PlicoAirhand.exe`。

- **仅为我安装**（默认）使用 `%LOCALAPPDATA%\Programs\PlicoAirhand`，无需管理员权限。登录后可远程访问，无法操作锁屏、登录界面、UAC 弹窗或管理员窗口。
- **为所有用户安装**使用 `%ProgramFiles%\PlicoAirhand`，需要管理员授权并注册 `PlicoAirhand` 系统服务，支持登录前远程访问。

升级沿用已有安装范围。切换范围前请备份安装目录中的 `config.toml`，卸载后再安装。旧版与原版 Airhand 共用目录，新安装包不会接管旧服务或迁移旧目录的 `config.toml`。旧服务可能仍在运行。

在 GitHub Actions 的 Release 工作流中手动运行，保持 `release` 关闭即可测试全部平台，只上传 Actions artifacts。macOS 两种架构都在 Apple Silicon runner 上编译。Windows 未签名，macOS 未做 Developer ID 签名和公证。

推送 main 后，release-plz 维护版本和 CHANGELOG 的 PR。需在仓库 Settings → Actions → General → Workflow permissions 允许 GitHub Actions 创建 PR。合并发布 PR 后生成 `vX.Y.Z` 标签和 GitHub Release 草稿，不向 crates.io 发布。五个 Anvix 打包任务全部成功且八个产物校验通过后，上传安装包、便携包和 SHA256SUMS，回读校验后公开。失败时可在原工作流重跑失败的任务。手动勾选 `release` 仅在 main 上运行正式流程。

### Linux 打包

CI 使用 Ubuntu 24.04 的 x86_64 和 ARM64 原生 runner。除编译依赖外，打包机需要安装以下工具和插件。

```bash
sudo apt install dpkg-dev squashfs-tools gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-bad gstreamer1.0-pipewire gstreamer1.0-libav
mise exec -- anvix package :installer :appimage
```

`:installer` 使用 dpkg-shlibdeps 生成 .deb 的动态库依赖。`:appimage` 使用 Anvix 校验对应架构的 Type 2 runtime，将应用、桌面入口、图标和许可证打入 SquashFS。两者都使用系统 GStreamer 1.22 或更高版本。AppImage 沿用系统的插件搜索路径和缓存。上面的插件包用于运行和验证，Wayland 采集还需 PipeWire。

AppImage 仍依赖兼容的 glibc、GLib、桌面和音频系统库，硬件加速需要本机驱动。下载后赋予执行权限再启动。没有 FUSE 时可用解压运行模式。

```bash
chmod +x dist/*.AppImage
dist/*.AppImage --appimage-extract-and-run --check-video
```

## 生成预览

```bash
anvix run --debug :plico-airhand -- reports/airhand.png
anvix run --debug :plico-airhand -- reports/airhand-home-controller-devices-wide-light.png
anvix run --debug :plico-airhand -- reports/airhand-copy-feedback.png
anvix run --debug :plico-airhand -- reports/airhand-pairing-locked-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-controller.png
anvix run --debug :plico-airhand -- reports/airhand-controller-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-controller-devices.png
anvix run --debug :plico-airhand -- reports/airhand-controller-devices-editing.png
anvix run --debug :plico-airhand -- reports/airhand-controller-pairing.png
anvix run --debug :plico-airhand -- reports/airhand-controller-pairing-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-controller-offline.png
anvix run --debug :plico-airhand -- reports/airhand-controller-server-error.png
anvix run --debug :plico-airhand -- reports/airhand-controller-server-error-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-app-menu-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-app-menu-long-content-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-app-menu-long-content-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-settings.png
anvix run --debug :plico-airhand -- reports/airhand-settings-compact.png
anvix run --debug :plico-airhand -- reports/airhand-settings-connected.png
anvix run --debug :plico-airhand -- reports/airhand-settings-connected-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected.png
anvix run --debug :plico-airhand -- reports/airhand-connected-connection-info-wide-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-fullscreen.png
anvix run --debug :plico-airhand -- reports/airhand-connected-fullscreen-quality.png
anvix run --debug :plico-airhand -- reports/airhand-connected-fullscreen-session-failed.png
anvix run --debug :plico-airhand -- reports/airhand-connected-sync-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-sync-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-fullscreen-switcher-preview-compact.png
anvix run --debug :plico-airhand -- reports/airhand-fullscreen-switcher-preview-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-shortcuts.png
anvix run --debug :plico-airhand -- reports/airhand-connected-shortcuts-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-clipboard-menu-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-audio-menu-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-mic-menu.png
anvix run --debug :plico-airhand -- reports/airhand-connected-quality-enhance-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-confirm-host-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-reconnecting-compact.png
anvix run --debug :plico-airhand -- reports/airhand-connected-approving-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-session-failed-pairing-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-connected-session-failed-retried-compact-english.png
anvix run --debug :plico-airhand -- reports/airhand-enhance-surface-high.png
```

默认渲染 Host；文件名还可包含 `copy-feedback`、`pairing-locked`、`controller`、`devices`、`editing`、`pairing`、`offline`、`server-error`、`settings`、`connected`、`connection-info`、`fullscreen`、`reconnecting`、`session-failed`、`shortcuts`、`quality`、`enhance`、`confirm-host`、`wide`、`compact` 或 `english`，用于覆盖复制反馈、配对暂停、Controller、设备管理、首次连接恢复、已建立会话的连接安全说明、沉浸全屏/重连/失败状态、设置、会话、画质增强、模式切换确认、1280px 宽视图、720px 紧凑视图及英文界面。`enhance-surface-off` / `enhance-surface-high` 会让离屏渲染器实际执行关闭或高档 GPU shader，适合做像素对比。`reports/` 是本地生成目录，不进入版本控制。

## 验证

```bash
anvix fetch airhand
cargo fmt -- --check
cargo check
anvix test --debug
cargo clippy --all-targets -- -D warnings
```

Linux 实时内存流与外部纹理可用 vendored 端到端探针复验（输入为 Annex-B H.264）：

```bash
WGPU_BACKEND=gl PLICO_VIDEO_ZERO_COPY=1 \
  cargo run --manifest-path vendor/plico-video/Cargo.toml \
  --example live_gpu_probe --features mpv-wgpu-gl -- sample.h264
```

若探针运行在只有 llvmpipe 的 Xvfb 中，需要额外设置 `PLICO_VIDEO_ALLOW_SOFTWARE_GPU=1`；这只能验证内存流和 GL 合成，不代表硬件解码或 zero-copy 性能。

原生 Wayland 测试每次采集一帧。请在 Wayland 会话中运行，在系统弹窗中允许共享。检查重连时，连续运行两次最后一条命令。

```bash
anvix fetch airhand
cd .anvix/external/by-name/airhand/client/src-tauri
cargo test --lib host::wayland::tests::wayland_capture -- --ignored --nocapture
```

排查 macOS 连接 KDE Wayland 黑屏时，先在控制端的画质设置中选择 H.264，再移动被控端窗口观察画面。需要日志时，先完全退出两端的 Airhand（包括托盘），在各自的项目根目录运行以下对应命令。

```bash
# Linux 被控端
AIRHAND_LOG=airhand_lib::host::wayland=info,airhand_lib::host::capture=info,airhand_lib::host::pipeline=info mise exec -- anvix run --debug :plico-airhand

# macOS 控制端
PLICO_VIDEO_DEBUG=1 mise exec -- anvix run --debug :plico-airhand
```

控制端的 `first packet`、`first decoded image`、`first image ready for display` 分别表示视频包进入解码器、解码产生图像、图像交给界面。最后一步仍无法确认屏幕实际显示结果。分享日志前请隐藏设备名、会话标识和连接信息。

真实 H.264、HEVC、AV1 单包解码测试默认忽略。系统 `ffmpeg` 生成样本，GStreamer 必须在下一包送入前输出画面：

```bash
cargo test gstreamer_decodes_one_access_unit_without_waiting_for_the_next -- --ignored --nocapture
```

三平台均可运行 `plico-airhand --check-video`，无需连接远端。它强制通过 GStreamer 软件插件解码 H.264 和 AV1 4:4:4 单帧，检查彩条细节，并创建 HEVC 软件管线。验证硬解时，查看真实会话日志中的 `GStreamer decoded` 和插件名。

真实链路可用两个 Xvfb 显示器各运行一个 `plico-airhand` 实例。若从 Wayland 桌面内启动 Xvfb，两个实例都要显式设置 `XDG_SESSION_TYPE=x11` 并清空 `WAYLAND_DISPLAY`，否则 Host 会按父会话类型错误地等待 portal。测试已验证第一个实例作为 Host 显示真实控制码/配对码，第二个实例作为 Controller 与其配对、经直连显示第一个实例的实时桌面，并从 Plico surface 回传点击、文本和回车执行命令，结果再由视频传回 Controller。Xvfb 的 llvmpipe 按设计使用 CPU 视频回退。快捷键也已用 Host 端 `xev` 验证，组合键的按下顺序和释放逆序与 Tauri 版一致。
