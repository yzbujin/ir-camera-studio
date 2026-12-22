# Windows Hello 红外相机 Studio (`ir-camera-studio`)

使用 **Rust + Windows Media Foundation + Direct3D 11 + HLSL** 全链路 GPU 硬件加速打造的 Windows Hello 红外摄像头软件。单文件免安装、双击即用，无需 `.NET`、无需 MSIX 侧载与证书。

## 核心特性

- **DXGI GPU 零拷贝采集**：通过 Media Foundation `KSCATEGORY_SENSOR_CAMERA` + `IMFDXGIDeviceManager` 直接枚举并零拷贝采集 Windows Hello 红外摄像头（同时支持普通 RGB 摄像头与分辨率/帧率切换）。
- **GPU 智能去闪烁（默认开启）**：通过轻量级 `16×16` 浮点 GPU 亮度探测，自动识别 Windows Hello 红外补光灯的亮/暗交替频闪，从首帧起精准滤除暗帧，丢帧时自动纠偏，预览、拍照和录像全程无闪烁。
- **HLSL GPU 实时画质增强**：支持 `L8` / `L16` / `D16` / `NV12` / `YUY2` / `BGRA8`，内置自动动态范围拉伸（解决 10/12/16 位红外传感器偏暗问题）、锐化、亮度/对比度/伽马、镜像翻转，以及一键滤镜预设（`原色红外`、`细节增强`、`夜视绿`、`热成像`、`火焰`、`反色`）。
- **无卡顿拍照 + 硬件 H.264 录像**：
  - 异步 PNG 拍照（16 位红外传感器可选同步保存原始 16-bit 灰度 PNG）。
  - 基于 `ID3D11VideoProcessor` (BGRA → NV12) + `IMFSinkWriter` 的 **GPU 零拷贝 NV12 + 硬件 H.264 MP4 录像**（自动回退软件编码保证兼容性）。
- **轻量单文件免安装**：约 3.4 MB 独立 `.exe`，无外部运行库依赖，关闭窗口自动释放设备并熄灭红外灯。

## 快速使用（免安装）

1. 前往本仓库右侧 [**Releases**](../../releases/latest) 页面下载最新的 **`IRCameraStudio.exe`**。
2. 双击直接运行，软件会自动连接本机的 **Windows Hello 红外摄像头**。
3. 常用操作与快捷键：
   - **拍照**：点击底部「拍照」按钮，或按 `空格` / `F2`。
   - **录像**：点击「开始录像」按钮，或按 `R` 开始/停止。
   - **暂停画面**：点击「暂停」或按 `P`。
   - **镜像翻转**：按 `M` 或在「画质调节」中切换。
   - **红外去闪烁**：默认开启「智能去闪烁」，点击底部 `去闪烁: 智能` 或在「画质调节」中切换 `智能 / 偶数帧 / 奇数帧 / 关闭`。
   - **查看照片/视频**：点击「打开目录」，默认保存至 `此电脑 → 图片 → IRCamera`。

## 从源码编译

需要 Windows 10/11（x64）、Rust 工具链（`stable-x86_64-pc-windows-msvc`）与 MSVC Build Tools：

```powershell
cargo build --release
```

编译产物位于 `target\release\ir-camera-rs.exe`。

运行硬件端到端自测（验证红外摄像头枚举、DXGI 零拷贝、智能去闪烁、PNG 拍照与 2 秒硬件 H.264 MP4 录像）：

```powershell
.\target\release\ir-camera-rs.exe --self-test
```

## License

[MIT](./LICENSE)
