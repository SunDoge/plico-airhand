# plico-airhand

用 [Plico](https://github.com/SunDoge/plico) 构建的 [Airhand](https://github.com/sqlpxc/airhand) 原生远程桌面客户端，支持 Linux、Windows 和 macOS。同一应用可作为控制端或被控端，也能连接远程终端。

## 首次连接

1. 在被控端打开 Airhand，查看本机的 6 位控制码和配对码。
2. 在控制端输入对方的控制码，选择「连接」或「终端」，按提示输入配对码。
3. 下次从「我的设备」直接连接，应用会恢复该设备的画质、声音和剪贴板偏好。

默认使用 Airhand 官方中继。Linux Wayland 被控端首次共享时，需要在系统弹窗中选择屏幕并允许控制。macOS 被控端需要授予屏幕录制和辅助功能权限。

## 从源码运行

安装 Git、Rust、[mise](https://mise.jdx.dev/) 和[系统依赖](https://github.com/SunDoge/plico-airhand/blob/main/docs/development.zh-CN.md#系统依赖)，在仓库根目录执行：

```bash
mise trust
mise install
mise exec -- anvix run --debug :plico-airhand
```

Anvix 会自动拉取 Airhand 并应用补丁。直接使用 Cargo 或 rust-analyzer 前，先运行 `mise exec -- anvix fetch airhand`。

## 测试与打包

```bash
mise exec -- anvix test --debug
mise exec -- anvix package :installer
```

Linux 可用 `mise exec -- anvix package :installer :appimage` 同时生成 .deb 和 AppImage。Windows 便携包使用 `:portable`。产物保存在 `dist/`。

Linux 两种包均使用系统 GStreamer。.deb 由包管理器安装依赖。使用 AppImage 时，Debian / Ubuntu 用户可先安装视频插件：

```bash
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav
```

[开发指南](https://github.com/SunDoge/plico-airhand/blob/main/docs/development.zh-CN.md) · [发布版本](https://github.com/SunDoge/plico-airhand/releases)
