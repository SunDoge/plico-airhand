# plico-airhand

参考 Airhand 控制台、使用 [plico](https://github.com/SunDoge/plico) 构建的双角色原生桌面 GUI。
界面不使用 WebView，桌面宿主与渲染由 `plico-desktop` / wgpu 提供；同一程序既可作为 Host，也可作为 Controller。

## 已实现

- 参考 Tauri 版的中性浅色和深色主题。可在「设置 → 外观」即时切换，选择保存在 Plico 独立的外观设置文件中。首页同时显示本机、连接和已保存设备，窄窗口将两张主卡片上下排列。首页、会话标签和设置统一在标题栏
- Host：注册并持久化真实控制码，复制/更换控制码与配对码，管理已配对设备与当前控制者；复制后显示短暂成功反馈，配对暂停时隐藏已经不可用的旧配对码
- Host：复用 Airhand 的原生平台采集、硬件编码和 OpenH264 回退、音频链路及键鼠注入
- 直接复用 `airhand-link` 的 QUIC 信令、配对与端到端加密会话
- 远程终端：输入控制码后选择「终端」，或点击「我的设备」卡片上的终端图标。连接通过 Airhand 的配对和端到端认证建立。支持 ANSI 输出、交互输入、滚动、复制粘贴、尺寸同步和短线重连。关闭终端标签会结束远端 shell。被控端可在共享 Airhand 配置中设置 `remote_terminal = false` 禁用终端。
- Controller：接收 Airhand 原生媒体包并显示真实远程桌面；Linux 默认走 GStreamer 逐包解码，H.264 保留 OpenH264 兜底。H.264/H.265 的 libmpv 外部纹理路径可通过实验性的 `gpu-video` feature 开启。Windows 对 H.265/AV1 使用系统 Media Foundation 硬件 MFT；macOS 对 H.265/AV1 使用硬件 VideoToolbox。只有系统明确支持且能建立对应解码路径的格式才参与能力协商
- 远程画面等比缩放、实时分辨率 / FPS / 码率 / RTT / 直连状态，并显示实际编码器名称及软件/硬件编码类型；连接状态可打开与 Tauri 版同等信息的说明，解释直连/中转路径、自动选路和端到端加密安全码的核验方法；窄窗口优先保留会话标签和操控按钮；画质、快捷键、显示器、会话切换、连接安全和中转详情面板均可按 `Esc` 关闭，关闭按键不会误发给远端
- 鼠标移动与按键、滚轮、W3C 物理键码回传；高精度触控板的小数滚动量会像 Tauri 版一样累计后发送，慢速双指滚动不再被逐帧取整丢失；Plico Shell 的逻辑后退/前进事件会还原为远端鼠标侧键，不再被空物理键码过滤
- 6 位控制码、首次连接配对码，以及与 Tauri 版一致的省流、均衡、流畅、高清、原画五档预设；空闲连接页会直接说明怎样从远端 Windows 托盘或 macOS 菜单栏找到控制码，需要配对时显示明确字段名和取码位置，中转异常时说明正在自动重试、无需反复点击连接；手动输入控制码始终使用表单选择的画质（已保存设备仍恢复自己的声音、剪贴板等开关），只有点击“我的设备”连接时才用该设备保存的画质覆盖草稿
- 持久化控制端身份和“我的设备”，保存恢复凭证、远端公钥，以及每台设备独立的画质、剪贴板、声音、麦克风、音画同步和缩放偏好
- “我的设备”支持名称/控制码搜索、`Esc` 清空搜索、重命名、移除和 6 秒撤销；与 Tauri 一样可直接点击设备名称/状态区域或聚焦后按 Enter 打开，进入行内改名时完整选中旧名称，首次输入或粘贴可直接替换，并可按 Enter 或点击保存提交、按 Esc 或点击取消放弃，在输入框失焦时自动保存；设备别名与 Tauri 共用 200 字符持久化上限，不会被 Plico 额外截短；没有可用名称时统一显示带空格的六位控制码；每行按相同规则显示本地化最近连接时间（包括“昨天 / yesterday”，超过 30 天显示本地日期）与保存画质，已有真实会话标签则改为显示在线、连接、等待、重连或中断状态并通过统一入口切换，关闭当前草稿且避免重复连接；首次失败草稿不会被误标成“当前”，仍可从设备行重试；切换到另一台保存设备时先清除上一目标的恢复凭证与公钥；保存失败时保留原列表并显示原因；旧恢复凭证被远端撤销时，首次连接会自动丢弃凭证并用控制码安全重试一次
- 异常断线自动重连；远端离线时等待上线通知并自动恢复
- 已建立的会话在等待上线、自动重连或连接失败时保留最后画面、设备标签和工具栏，在画面上显示不可穿透的状态卡；失败状态会像 Tauri 一样区分刚发生的“连接已中断”和已经自动尝试过的“无法重新连接”；失败后可原地重新连接/重新配对或关闭会话，不会退回并混入“新建连接”表单
- 保留并翻译结构化连接错误：只在身份/配对问题时要求配对码，等待和自动重连期间禁止重复发起连接；连接中的目标输入会锁定，失败后修改控制码会立即清除上一目标的错误、恢复凭证和公钥，且拒绝以 `0` 开头的无效控制码
- 中转服务器断开时显示真实原因、每 5 秒等待恢复且不消耗普通会话的重试次数；恢复后立即续连
- 多显示器发现与切换；工具栏以单一入口打开屏幕选择器，显示名称、主屏和分辨率，避免多屏设备挤占操作空间；适应窗口时按实际设备像素向远端请求不超过显示区域的分辨率，连续缩放停稳 400 ms 后才重建编码器，多会话网格按每个格子分别请求，接近原尺寸时保持 1:1 避免二次采样发虚；会话中可精调分辨率、1–120fps、0.5–50Mbps 码率、自适应、H.264/H.265/AV1，码率使用与 Tauri 相同的对数刻度以兼顾低码率精调和高码率范围，编码按钮按 AV1 → H.265 → H.264 排列；新连接按本机能力使用同一优先级，已保存设备继续使用各自的编码偏好
- 控制码输入支持直接粘贴 Tauri 版相同的 12 位“控制码 + 配对码”（空格和连字符可保留），连接表单会同时填入两段六位数字；控制码或配对码完整后可直接按 `Enter` 提交；打开新连接时自动聚焦控制码，远端要求首次配对或身份重新确认时自动把焦点移到刚出现的配对码输入框，“清空”会同时重置控制码、配对码、失败身份状态和草稿画质
- 与 Tauri 版一致的关闭/低/中/高四档本机画面增强：只在 100% 或放大显示时由 GPU 执行 Catmull-Rom 放大与自适应亮度锐化，不改变远端编码或网络带宽；选择持久化到 `config.toml`
- 与 Tauri 版相同的双向系统剪贴板同步、同步开关和“输入剪贴板”
- 原生 Opus 远端声音播放，包含丢包补偿、输出设备采样率转换，以及与 Tauri 版一致的 40–400 ms 自适应抖动缓冲：按每包到达/采集时间提前扩容、记住最近约一分钟的最大晚到量作为回落下限、把超过 250 ms 的停顿视为断线重新取基准，并以 ±1%/2% 微调播放速度维持目标；支持 CPAL 暴露的 8/16/24/32/64 位有符号与无符号 PCM、f32 和 f64 默认输出格式，默认设备中断或切换后每两秒自动重连并丢弃停顿期间的陈旧音频，工具栏显示当前目标延迟
- 可选的自适应音画同步：根据远端采集时间与本机音频播放时钟延迟视频，视频持续落后时自动增加音频缓冲；呈现等待不会阻塞 H.264 解码；A/V 控制会实时显示等待时钟、已同步、视频延迟或音频额外缓冲的毫秒数
- 控制端麦克风：CPAL 采集并混为单声道、重采样到 48 kHz、按 20 ms 编码 Opus 后发送；支持 CPAL 的全部标准整数与浮点 PCM 输入格式，根据远端 `ready` / 无设备 / 占用 / 失败状态自动启停；本机输入设备中断时保留用户的开启偏好、暂时停用 Host 虚拟麦克风，并在设备恢复后自动重新启用
- 按 Windows / Linux / macOS 远端平台选择的快捷键面板，以及 Android 远端声明支持的系统操作
- 组合键逆序释放，且在切换显示器、失焦和指针取消时释放全部按键；macOS 控制端会把 Caps Lock 状态事件转换成完整点按，并在 Command 松开时补发系统可能吞掉的普通键抬起事件，避免远端粘键
- 会话原生沉浸全屏：隐藏标题栏、会话标签和控制栏，远程画面占满窗口；与 Tauri 版一致，鼠标移到顶边会恢复距顶端 8px、居中且最大宽度 1100px 的浮动控制栏，菜单在工具栏下方并沿它的右边界展开，且始终提供直接断开当前会话的操作；多会话时可按设备别名和在线/重连/中断状态直接切换且保持全屏；画质/快捷键面板打开、远端警告或会话中断时也保持可见；系统快捷键或窗口管理器退出原生全屏后会立即同步恢复普通界面，不会继续隐藏标题栏；720px 窄窗口及受限的全屏工具栏会自动收紧文案和间距
- 远程画面可在适应窗口和 100% 原始大小之间切换；原始大小超出窗口时用滚轮/触控板平移，`Shift + 滚轮` 横向平移
- 接收并缓存远端 RGBA 光标形状/可见性，按远端显示器比例和热点在本地实时绘制，同时隐藏系统光标；可选择在画面已包含光标时关闭本地光标以避免双光标；远端隐藏光标或手动锁鼠时发送连续相对移动，按住鼠标键转视角期间会忽略远端光标短暂出现，最后一个键松开后再切回绝对坐标，避免游戏光标闪烁造成反复锁定和视角跳动；并在 X11、Windows、macOS 上临近画面边缘时无感回中；每个会话第一次进入相对鼠标模式时会显示 4 秒非阻塞提示，明确长按 `Esc` 和 `Ctrl + Alt + Shift + M` 两种解除方式，全屏隐藏控制栏时仍可见
- 显示远端 Wayland、无显示器、采集失败和系统权限不足等真实协议提示，恢复后自动撤下对应警告；与 Tauri 版一样可手动关闭提示，但不会清除声音/采集故障详情，后续新警告仍会重新显示
- Linux 原生 Wayland Host：复用 Airhand 的 Portal、PipeWire 采集和输入注入。系统允许保存授权时，断开后可以恢复授权并重新连接
- 标题栏中转状态可点击查看当前地址、证书固定状态和结构化连接错误，支持 `Esc`/关闭按钮退出并可直达完整设置；标题栏齿轮直接打开完整设置，旁边的“⋯”打开快捷菜单，展示版本、设备名、语言、配置路径、Controller 快捷键与 Host 切换，再按需进入完整设置与关于页；复制路径后的成功状态与 Tauri 一样在 1.5 秒后自动复原；点击外部关闭后恢复到触发器或远程画面，超长设备名/路径会安全省略，矮窗口可滚动
- 设置页显示 macOS 屏幕录制/辅助功能与 Wayland portal 的真实授权状态，提供对应系统设置入口或重新授权步骤，并在状态变化后自动刷新
- 登录时自动启动：Linux 使用 XDG Autostart 并通过 `--background` 只启动托盘 Host、不弹出主窗口，macOS 复用系统登录项；设置页显示真实状态、系统审批要求和写入失败原因，切换不会阻塞界面
- 根据系统语言默认显示简体中文或英文，可在设置页和托盘菜单中即时切换；切换不会中断 Host 或远程会话；握手、重连、等待画面、解码失败/回退和 GPU 回退等运行时状态也会随界面语言本地化，同时保留底层诊断详情
- Host 与 Controller 共用 Tauri 版的同一个 `LinkConfig`、证书信任存储和 `config.toml`，不会连到不同服务器
- Windows 安装版复用 Airhand 的 SYSTEM 服务与受保护命名管道：服务/Agent/安装升级命令由 Plico 入口分发，Host 状态与控制命令不再另起重复实例，身份和设备配置由服务代写；当前已通过 Windows 交叉构建，仍需在真实安装包中验收锁屏、UAC 和升级
- 系统托盘支持关闭窗口后继续作为 Host 运行、恢复窗口、切换 Host/Controller、复制或更换控制码/配对码、忘记配对设备、断开全部控制端和退出；Host 页面列出正在控制本机的设备、地址与实际可用的安全码，未上报名称时与 Tauri 一样显示“未知设备”，没有安全码时不显示空标签；从控制端关闭窗口时，空闲工作区会先切回 Host，存在活动会话则必须确认断开后才隐藏，取消会保留窗口和会话；更换控制码或清除配对前会明确说明影响并要求确认
- macOS 安装版在设置页和托盘提供“卸载 Airhand…”：先断开 Host/Controller 并注销登录项，冻结配置守护线程，清除本 App 的隐私权限、共享配置、缓存、崩溃报告和菜单栏偏好，再用系统文件管理器把 `.app` 移入废纸篓；只有从真实 `.app` 运行时才显示入口，删除路径异常时拒绝操作并逐项报告失败
- 单实例启动：重复启动只会恢复已有窗口，不会重复注册 Host 或创建第二个托盘
- Host / Controller 任务切换及可键盘操作的 Plico 原生控件
- 从 Controller 切回 Host 时会统计正在连接、已连接、等待上线和计划重连的会话，确认后统一断开并清空控制台工作区；取消或按 `Esc` 会保留全部会话
- 已连接时仍可从标题栏进入设置；控制端设置提供“切换为被控端”入口和常用多标签快捷键速查，包括 `Ctrl+1…9` 按位置跳转且 9 始终选择最后一个标签；`Ctrl+0` 不会被误识别，不必依赖系统托盘完成模式切换
- Controller 多会话标签与实时网格总览：标签和网格项分别标出在线、连接、审批、等待上线、重连和中断，避免后台失败会话看起来仍在线；标签的辅助功能名称同时读出设备名、控制码和本地化状态，各关闭按钮明确读出将断开的目标，新建与重开按钮包含对应快捷键，不再只有无法区分的符号；所有标签复用一条中转服务器连接，各自保持真实远程会话、画面解码和断线恢复；不可见标签自动降到 5 fps，重新显示时恢复用户画质并请求关键帧，网格中的所有会话则保持完整帧率；总览与 Tauri 一样作为会话标签之前的固定首项并显示设备数，提供每台设备的独立进入/断开操作和“添加设备”卡片，三类操作均为可用键盘聚焦和辅助功能调用的原生按钮，焦点所在卡片显示边框；断开后只剩一台时继续保留总览标签及其快捷键顺序，离开总览后才按单会话规则隐藏，最后一台关闭后回到新连接；只有当前单会话播放声音和使用麦克风，误关后可重新打开，当前已有新连接草稿时会原位转换而不是额外留下草稿；标签超过窗口容量时按实际宽度分页，当前标签始终可见，左右导航可进入隐藏标签；与 Tauri 一样只保留一个固定在最右侧的“新连接”草稿，空白、已输入部分控制码、首次连接中或首次失败的草稿都不可参与排序，重复新建会切回它而不会堆出标签，作为唯一标签时关闭按钮、中键和 `Ctrl+W` 均不会清空草稿；若输入或点击的设备已经有真实会话标签，会丢弃草稿并直接切回已有标签，失败标签在原位重连，不会建立重复会话或把草稿记进“最近关闭”；首次连接失败但还没有远端工作区时仍按草稿处理，从“我的设备”重试会恢复该设备保存的画质和开关；关闭最后一个真实会话会彻底清除上一台设备的画质、声音、剪贴板、恢复身份和鼠标锁提示，新建或关闭当前标签时也会按 Tauri 行为退出沉浸全屏；标签像 Tauri 一样在主键按下时立即切换，拖动非当前标签不会等到松开才反馈，并在发生排序后吞掉释放点击；支持中键关闭、鼠标拖动、标签栏箭头与 `Ctrl+Shift+PageUp/PageDown` 左右排序，以及 `Ctrl+T`、`Ctrl+Shift+T`、`Ctrl+W`、`Ctrl+Tab` / `Ctrl+PageUp` / `Ctrl+PageDown`、`Ctrl+1…9`；在线远程画面独占键盘，非交互的设备总览仍可使用这些标签快捷键

Windows 发布机按下文安装 mise、Anvix 和构建依赖后，再安装 Python 3.11+ 和 NSIS（makensis 需在 PATH 中），即可生成 per-machine 安装包：

```powershell
.\packaging\windows\build-installer.ps1
```

脚本会构建 MSVC release 可执行文件，输出安装包和 ZIP 到 `dist\windows`。安装器原地升级前会停止服务并等待旧进程退出，安装后注册 SYSTEM 服务；卸载时移除服务、开机启动项、配置文件和开始菜单入口。
- plico 确定性离屏预览，便于无桌面环境下做视觉回归

控制端尊重用户保存的编码选择；只有本机无法解码或对方无法编码时，才按 AV1、H.265、H.264 的能力顺序回退。Linux 将每个视频访问单元通过 `appsrc` 送入 GStreamer，并从 `appsink` 读取 RGBA。AV1 和 HEVC 优先尝试 VA-API 或 NVDEC，H.264 优先使用低延迟的 GStreamer libav 解码器。硬件插件失败时先尝试 GStreamer 软件解码，必要时协商回退到 H.264，由 OpenH264 兜底。当前 RGBA 路径需要上传到 wgpu。Windows 会枚举并实际配置 `MFT_ENUM_FLAG_HARDWARE` 解码器，以异步 NeedInput/HaveOutput 事件驱动 H.265/AV1 解码，把系统内存 NV12 转成渲染器使用的 RGBA；缺少系统编解码扩展、硬件 MFT 无法激活或类型协商失败时不会对远端声明该格式。macOS 先用 `VTIsHardwareDecodeSupported` 判断 HEVC/AV1 硬解能力：HEVC 收到 VPS/SPS/PPS 后把 Annex-B NAL 转成 CoreMedia 样本；AV1 从 low-overhead temporal unit 解析 Sequence Header、生成 AOM `av1C` 配置记录并把完整 OBU 样本交给 VideoToolbox。两者均使用硬件专用会话并输出 RGBA，不支持的机器不会声明相应格式。Windows 与 macOS 路径仍需对应真机码流烟测。本地“适应/100%”不会改写用户保存的画质：适应模式只对本次会话临时采用更严格的显示区域上限，100% 模式解除该临时上限。

麦克风功能与 Tauri 版使用同一协议。控制端会根据远端报告的虚拟麦克风能力显示开关和驱动状态。

Linux Host 会按会话类型选择后端。X11 使用 MIT-SHM/XTest，Wayland 使用 xdg-desktop-portal 的 RemoteDesktop/ScreenCast 接口与 PipeWire。首次连接时，在被控端的系统窗口选择显示器并允许共享与控制。如果系统授予持久授权，后续连接会复用它。被控端锁屏时需在本机解锁后重连。

Plico 的窗口句柄扩展现已用于隐藏系统光标，远端光标由渲染层按协议形状、热点和显示比例实时绘制；画质面板中的“本地光标”与 Tauri 版一样是所有会话共用并持久化的本机偏好。远端隐藏光标或用户手动锁定鼠标时发送相对移动；按着鼠标键时将远端最新可见性和本地生效状态分开，松开最后一个键才结算短暂出现的光标，避免游戏转视角时在相对/绝对坐标间抖动。X11、Windows、macOS 上临近远程画面边缘时会把本机指针无感回中，合成移动不会发给远端，因此连续转向不再停在窗口边缘。可用工具栏、`Ctrl + Alt + Shift + M` 或长按 `Esc` 解除；720px 窄窗口隐藏工具栏按钮但保留快捷键。

## 运行

安装 Git、Rust 和 [mise](https://mise.jdx.dev/) 后，在仓库根目录执行：

```bash
mise trust
mise install github:SunDoge/anvix
mise exec -- anvix run --debug :plico-airhand
```

首次构建会下载 Plico `v0.10.0`（锁定提交 `a5e49af4`）的源码与 Rust 依赖。项目保留两个本地补丁，`vendor/plico-wgpu` 在创建 GLES 实例时传入窗口显示句柄，`vendor/plico-video` 在本地精简的 mpv 后端上增加有界实时码流输入。

### 打包与发布

本地 mise 跟随 Anvix 最新版，发布工作流固定使用 0.3.1。打包需要 Python 3.11+。在仓库根目录执行以下命令，Windows 可用上面的 PowerShell 入口。

```bash
mise exec -- anvix package
```

Anvix 从 Cargo.toml 读取版本，将产物和 SHA-256 校验文件导出到 `dist/`。只要安装包可用 `anvix package :installer`，Linux 或 Windows 便携包可用 `anvix package :portable`。推送 `ci/macos/*` 分支可单独测试两种 macOS 架构。推送与 Cargo 版本对应的 `macos-vX.Y.Z` 标签会构建并发布两份内含 Airhand.app 的 DMG 和 SHA256SUMS。

| 平台 | 架构 | 产物与要求 |
| --- | --- | --- |
| Ubuntu 24.04 | x86_64、aarch64 | deb、tar.gz。打包需要 dpkg-dev，deb 自动推导动态库依赖，tar.gz 仍需系统 GStreamer 和解码插件 |
| Windows | x86_64 MSVC | NSIS 安装包、ZIP。安装包管理 SYSTEM 服务，ZIP 不安装服务 |
| macOS | Apple Silicon、Intel | 每种架构一个 DMG。使用 macOS SDK 和 hdiutil，保留上游隐私说明和权限，应用仅做 ad-hoc 签名 |

在 GitHub Actions 的 Release 工作流中手动运行，保持 `release` 关闭即可测试全部平台，只上传 Actions artifacts。macOS 两种架构都在 Apple Silicon runner 上编译。Windows 未签名，macOS 未做 Developer ID 签名和公证。

推送 main 后，release-plz 维护版本和 CHANGELOG 的 PR。需在仓库 Settings → Actions → General → Workflow permissions 允许 GitHub Actions 创建 PR。合并发布 PR 后生成 `vX.Y.Z` 标签和 GitHub Release 草稿，不向 crates.io 发布。五个构建任务全部成功且八个产物校验通过后，上传安装包、便携包和 SHA256SUMS，回读校验后公开。失败时可在原工作流重跑失败的任务。手动勾选 `release` 仅在 main 上运行正式流程。

### Airhand 依赖

激活 mise 后可直接执行以下命令。Anvix 默认构建 release 版本，日常开发用 `--debug`。

```bash
anvix build --debug :plico-airhand
anvix test --debug
anvix run --debug :plico-airhand -- --background
anvix build --release :plico-airhand
```

`BUILD.ts` 通过 `cargoWorkspace` 统一启用 `--locked` 和 `externalSources`。Anvix 按 `WORKSPACE.ts` 中固定的 v0.4.7 提交从 [官方 Airhand](https://github.com/sqlpxc/airhand) 拉取源码，应用 `patches/airhand-native-frontend.patch`，再把源码准备到 `.anvix/external/by-name/airhand`。无需单独拉取依赖或维护 fork。

单独使用 Cargo 或 rust-analyzer 前，可执行 `anvix fetch airhand` 准备路径依赖。切换分支或修改补丁后重新执行该命令，或直接用 Anvix 构建。请在 `patches/` 中维护改动。

升级 Airhand 时，修改 `WORKSPACE.ts` 中的完整提交哈希，按需调整补丁，执行 `anvix fetch airhand` 和 `cargo check` 更新锁文件，再执行 `anvix build --debug :plico-airhand` 和 `anvix test --debug`。一并提交补丁和有变化的锁文件。中继和远端客户端须使用兼容的 Airhand 协议版本。

### 系统依赖

Linux 构建需要 PipeWire 和 GStreamer 开发文件。Debian/Ubuntu 可安装 `libpipewire-0.3-dev libspa-0.2-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev pkg-config libclang-dev`。实验性的 `cargo run --locked --features gpu-video` 还需要 `libmpv-dev`，并会自动选择 OpenGL 后端。
Linux 运行时可安装 `gstreamer1.0-plugins-base gstreamer1.0-plugins-bad gstreamer1.0-libav`，以提供视频转换、码流解析与 VA-API/libav 解码插件。
Linux Controller 只会在真实 GPU 适配器上启用 libmpv 外部纹理路径。Xvfb 常见的 llvmpipe/softpipe/lavapipe 等软件光栅器会自动回退 CPU 解码，避免建立表面后只显示黑屏；`PLICO_VIDEO_ALLOW_SOFTWARE_GPU=1` 仅用于开发诊断，不建议日常运行。
默认使用官方中继地址和证书指纹。也可以改用支持 v10 的自建服务器：

```bash
AIRHAND_SERVER=relay.example.com:4433 \
AIRHAND_SERVER_FP=<服务器证书指纹> \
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

原生 Wayland 测试会验证断开后能再次采集画面。请在真实 Wayland 会话中运行，并在系统弹窗出现时确认授权：

```bash
anvix fetch airhand
cd .anvix/external/by-name/airhand/client/src-tauri
cargo test --lib wayland_portal_capture -- --ignored --nocapture
```

Linux 的真实 H.264、HEVC、AV1 单包解码测试默认忽略。系统 `ffmpeg` 生成样本，GStreamer 必须在下一包送入前输出画面：

```bash
cargo test gstreamer_decodes_one_access_unit_without_waiting_for_the_next -- --ignored --nocapture
```

Windows Media Foundation 硬件路径的实机烟测需要分别提供一个完整 H.265 Annex-B 关键帧和 AV1 OBU 关键帧：

```powershell
$env:AIRHAND_WINDOWS_HW_DECODE_TEST = "1"
$env:AIRHAND_HEVC_FIXTURE = "C:\path\keyframe.hevc"
$env:AIRHAND_AV1_FIXTURE = "C:\path\keyframe.obu"
cargo test decodes_real_hevc_and_av1_frames_through_media_foundation -- --ignored --nocapture
```

macOS VideoToolbox 硬件路径分别使用包含 VPS/SPS/PPS 的完整 HEVC Annex-B 关键帧，以及包含 Sequence Header OBU 的 AV1 temporal unit 烟测：

```bash
AIRHAND_MACOS_HW_DECODE_TEST=1 \
AIRHAND_HEVC_FIXTURE=/path/keyframe.hevc \
AIRHAND_AV1_FIXTURE=/path/keyframe.obu \
cargo test decodes_real_hevc_and_av1_frames_through_video_toolbox -- --ignored --nocapture
```

真实链路可用两个 Xvfb 显示器各运行一个 `plico-airhand` 实例。若从 Wayland 桌面内启动 Xvfb，两个实例都要显式设置 `XDG_SESSION_TYPE=x11` 并清空 `WAYLAND_DISPLAY`，否则 Host 会按父会话类型错误地等待 portal。测试已验证第一个实例作为 Host 显示真实控制码/配对码，第二个实例作为 Controller 与其配对、经直连显示第一个实例的实时桌面，并从 Plico surface 回传点击、文本和回车执行命令，结果再由视频传回 Controller。Xvfb 的 llvmpipe 按设计使用 CPU 视频回退。快捷键也已用 Host 端 `xev` 验证，组合键的按下顺序和释放逆序与 Tauri 版一致。
