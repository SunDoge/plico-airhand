# GPU zero-copy 可行性记录

## 结论

可以让 Controller 的**解码后画面**保持在 GPU 上，Linux 上最短的可落地路径是：

```text
Airhand H.264 Annex-B 字节流（CPU，小体积）
  → libmpv / FFmpeg VAAPI 硬解
  → VAAPI NV12 surface
  → EGL DMA-BUF interop
  → mpv 在 Plico/wgpu 所有的 GL texture 上做 YUV→RGB
  → Plico ExternalSurface 合成
```

这条路径没有 `AVFrame → CPU RGBA → queue.write_texture`，因此解码后的整帧像素不经过 CPU。网络收到的压缩码流仍然位于 CPU 内存中，这是正常的，也不属于通常所说的视频 zero-copy 范围。

`plico-airhand` 在 Linux 上通过实验性的 `gpu-video` feature 提供 libmpv 外部纹理。稀疏的裸流可能停在探测阶段，默认客户端使用 GStreamer 逐包解码，OpenH264 用于 H.264 兜底。当前 GStreamer 输出 RGBA，后续可以用相同的 appsink 接收 DMA-BUF。

```text
FFmpeg 硬件解码表面（例如 VAAPI NV12）
  → av_hwframe_transfer_data（回读 CPU YUV）
  → swscale RGBA（一次整帧转换/写入）
  → WidgetRasterImage（保留 CPU RGBA）
  → Plico 为 alpha 预乘再生成临时像素（一次整帧处理）
  → wgpu queue.write_texture（上传到 GPU）
```

没有可用硬件设备时，H.265/AV1 使用 GStreamer 软件解码，H.264 回退 OpenH264；后续 CPU RGBA 上传路径相同。

1280×720 RGBA 每帧约 3.5 MiB；60 fps 时，单次整帧遍历就是约 211 MiB/s，当前链路有不止一次。

## 已验证的证据

当前客户端使用 Plico 0.9.0 和 wgpu 31。升级后，实时流探针在 Intel GL 后端合成了 3 帧 H.264 视频，输出为 640 × 360。该次运行报告 `nvdec-copy`，未验证解码到显示全程零拷贝。

以下为升级前的验证环境：Intel Arrow Lake-S 核显、NVIDIA RTX 5080、Mesa 25.0.7、Intel iHD VAAPI 25.2.3、wgpu 30，以及用于功能链路测试的 Xvfb `:98`/`:99`。Xvfb 的 llvmpipe 不是硬件 GPU 验证环境。

### Plico 可合成 DMA-BUF

Plico 自带的 `dmabuf-probe` 在指定 Intel Vulkan 设备后通过：

```bash
MESA_VK_DEVICE_SELECT=8086:7d67! \
  cargo run -p plico-wgpu --features vulkan-dmabuf --example dmabuf-probe
```

结果：

```text
PASS: GBM 256x256 ARGB8888 DMA-BUF imported into wgpu and composed by Plico
caps=DeviceCaps { dmabuf: true, external_semaphore_fd: true }
```

默认选择高性能 RTX 5080 时，`wgpu-dmabuf 0.1` 没有暴露 DMA-BUF feature。因此“直接把多平面 NV12 导入 Vulkan/wgpu”不是当前最稳的首选方案；而且该 crate 当前只接受单平面图像，VAAPI 常见的 NV12 是多平面图像。

### Plico 外部 GL texture 合成通过

Plico 的 libmpv GPU probe 已经能让 mpv 直接渲染到 Plico/wgpu 采样的 GL texture：

```bash
WGPU_BACKEND=gl \
PLICO_VIDEO_PROBE_WIDTH=1280 \
PLICO_VIDEO_PROBE_HEIGHT=720 \
  cargo run -p plico-video --features mpv-wgpu-gl \
  --example gpu_probe -- sample.h264
```

结果为 `PASS`，画面由 Plico 正常合成。

项目内新增的实时流探针还会走 `mpv_stream_cb_add_ro`、有界队列和 `ExternalSurface`，而不是让 mpv 自己打开文件：

```bash
WGPU_BACKEND=gl PLICO_VIDEO_ZERO_COPY=1 \
  cargo run --manifest-path vendor/plico-video/Cargo.toml \
  --example live_gpu_probe --features mpv-wgpu-gl -- sample.h264
```

当前 Intel/Mesa GL 实测结果：3 个实时帧完成解码和合成，读回的 640×360 共 230,400 个像素均为有效画面。该探针证明自定义内存协议到 Plico 合成的端到端路径；硬件解码是否为真正的非 copy 模式仍以 `hwdec-current` 和后续真实网络性能验收为准。

软件 Mesa 适配器需要为探针额外设置 `PLICO_VIDEO_ALLOW_SOFTWARE_GPU=1`。正式 Controller 会识别 llvmpipe、softpipe、lavapipe 和 SwiftShader 并直接回退 CPU 解码，因为软件 GL 上不存在 zero-copy 收益，而且实测 libmpv FBO 可能只返回黑帧。这个环境变量仅用于诊断 GL 合成，不改变发布行为。

### 裸 Airhand 风格码流可以硬解且不回读

把裸 H.264 Annex-B 从标准输入持续送给 mpv，在 Xvfb 显示器上运行：

```bash
producer | DISPLAY=:98 mpv \
  --no-config --no-audio \
  --vo=gpu-next --gpu-api=opengl \
  --hwdec=auto --cache=no --untimed \
  --demuxer-lavf-format=h264 fd://0
```

关键日志：

```text
Using EGL dmabuf interop via GL_EXT_EGL_image_storage
Using hardware decoding (vaapi).
Decoder format: 1280x720 vaapi[nv12]
VO: [gpu-next] 1280x720 vaapi[nv12]
```

这证明 Airhand 当前传来的 Annex-B payload 可以直接进入 VAAPI 解码，并通过 DMA-BUF/EGL 留在 GPU 上。无需先封装 MP4、WebM 或 MPEG-TS。

## 当前实现

第一阶段已经只替换 Controller 的视频输出，网络协议、端到端加密、输入回传都不动：

1. Linux 可用 `--features gpu-video` 验证项目内的 `plico-video` / `GpuVideoSurface` 路径。
2. `plico-video` 使用低延迟内存流输入，没有生产环境匿名管道：
   - 用 `mpv_stream_cb_add_ro` 注册只读协议；
   - Airhand 的视频 payload 写入有界环形队列；
   - 队列满时丢到下一个关键帧，复用现有 Airhand 请求关键帧机制；
   - reset/重连时清空队列并重建 demux/decoder 状态。
3. `RemoteSurface` 继续负责鼠标和键盘坐标映射，但画面改为内部调用 `GpuVideoSurface::paint`，最终产生 `ExternalSurface`，不再创建 `WidgetRasterImage`。
4. 收到 `SessionEvent::Encoder` 时根据 codec/尺寸重建 GPU video engine；H.264 和 HEVC 进入 libmpv。AV1 通过默认的 GStreamer 路径逐包解码，避免低帧率时裸流 demuxer 等待更多数据而停在旧画面。
5. Linux 启动时若用户未指定后端则设置 `WGPU_BACKEND=gl`。Plico 的窗口实例会携带真实 display handle，确保交互窗口中的 GL surface 能正确建立；不支持 EGL/外部纹理、使用软件光栅器、跨 GPU 失败或驱动不兼容时，清理实时流、请求关键帧并降级到现有 CPU 路径，不结束会话。
6. 多会话网格继续组合各会话的 CPU raster；打开/关闭网格、切换增强或 A/V 同步时都会重置对应流并请求关键帧，避免两条解码路径切换后黑屏。

匿名管道适合原型，但不适合最终实现：写满会阻塞，seek/EOF/reset 语义不清晰，而且无法精确告诉 demuxer 丢帧边界。

## Host 端边界

“Controller 解码 zero-copy”和“整条链路 zero-copy”是两个任务：

- Windows Host 已经有 `DXGI texture → D3D11 video processor → Media Foundation encoder` 的 GPU zero-copy 路径。
- macOS Host 已经有 `ScreenCaptureKit CVPixelBuffer/IOSurface → VideoToolbox` 路径。
- Linux Host 当前是 `X11 MIT-SHM → CPU BGRA → OpenH264`，不是 zero-copy，也没有硬件编码器。
- Xvfb 的 framebuffer 本来就在系统内存中，因此它适合功能测试，不可能证明 Host 捕获 zero-copy。
- Linux Host 若要实现完整 zero-copy，当前阶段只考虑继续基于 X11 研究 DRI3/Present DMA-BUF，再接 VAAPI 或 NVENC；原生 Wayland/PipeWire DMA-BUF 捕获已明确暂缓，恢复适配时再作为独立任务评估。

因此近期可以先把 Controller 的解码与显示变成 zero-copy；Linux Host zero-copy 应作为独立里程碑。

## 验收条件

GPU 模式不能只以“能显示”为完成标准，至少需要同时满足：

1. 运行日志显示 `vaapi` / `nvdec`，不能是 `vaapi-copy` / `nvdec-copy`。
2. GPU 模式不再调用 `write_rgba8`、`WidgetRasterImage::from_rgba8` 或每帧 `queue.write_texture`。
3. Plico scene 中使用 `ExternalSurface`，纹理 revision 随新画面递增。
4. 断线、重连、编码器切换、分辨率变化和关键帧恢复均可工作。
5. 同一组 1080p60/4K60 测试中记录 CPU、GPU、帧率、端到端延迟和丢帧；GPU 模式应显著降低 Controller CPU，且不增加一帧以上延迟。
6. 不具备硬件/驱动能力时自动回退到现有软件解码，不能黑屏或直接结束会话。

