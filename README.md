<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/horizontal-dark.svg">
    <img alt="VV近程 (vv-local)" src="assets/brand/horizontal-light.svg" width="380">
  </picture>
</p>

# VV近程（vv-local）

**VV近程（`vv-local`）** 是可自建、低延迟、零拷贝硬件加速的跨平台远程控制与桌面串流软件，基于开源项目 [Farwing](https://github.com/djkcyl/farwing)（`AGPL-3.0-only`）持续增强打造，重点补齐并打磨了 **macOS 原生客户端（Apple Silicon / Metal / VideoToolbox / WKWebView 控制中心）**、跨平台输入控制体验与网络/编解码稳定性。

> **开源许可与衍生声明（AGPL-3.0-only §5(a)）**
> 本项目基于 [`djkcyl/farwing`](https://github.com/djkcyl/farwing) v0.2.1（`AGPL-3.0-only`）修改与衍生，最后修改日期：**2026-12-18**。
> 本项目继续严格遵循 [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE) 开源发布，完整保留上游版权与第三方许可声明（见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)）。

## 组件一览

| 组件 | 位置 | 说明 |
| --- | --- | --- |
| **macOS 原生客户端** | `src/platform/macos/`、`ui/macos-control-center/`、`packaging/macos/` | 原生 Metal + VideoToolbox 零拷贝硬解查看器、现代 Obsidian 暗色 `WKWebView` 控制中心、macOS 被控端与 LaunchAgent 后台服务 |
| **Windows 客户端** | 根目录（`Farwing.exe` / `vv-local-v*-windows-x86_64.exe`） | Windows 10/11 x64 主控、被控、无人值守系统服务、DXVA/DX11 硬件编解码与虚拟显示支持 |
| **自建中继服务端** | [`server/`](server/README.md) | Rust 单二进制服务端：HTTPS 管理面、WSS 在线协调、SQLite、TURN 凭据与内置 STUN/TURN、Web 控制台 |
| **共享协议与核心库** | [`crates/protocol`](crates/protocol)、[`crates/net`](crates/net)、[`crates/codec`](crates/codec)、[`crates/client-core`](crates/client-core) | Farwing Protocol v2 线缆协议（与原版 Farwing 服务端/协议保持兼容）、FCT v2 双通道控制传输、RS-FEC SIMD 与编解码核心 |

媒体流通过 WebRTC（DTLS-SRTP）端到端加密传输，中继采用标准 TURN，服务端不接触、不重编码音视频。

## 相对上游 Farwing v0.2.1 的主要增强

- **全功能 macOS 原生客户端**：
  - 原生 `Metal` + `VideoToolbox` 零拷贝渲染（支持 H.264 / H.265 / AV1、P010 10-bit HDR 与 4:4:4 管线）、CoreAudio + NetEq 音频播放；
  - 现代暗色 Obsidian `WKWebView` 控制中心（设备列表、快速搜索 `⌘K`、最近连接/置顶/备注、服务诊断与设置，移除冗余好友/聊天模块）；
  - 统一无边框原生远程窗口与悬浮设置面板（显示/声音/文件/工具弹窗不挤压远端画面）；
  - 解锁后**自动铺满虚拟屏**、持久化的分辨率/画质/剪贴板与文件同步偏好；
  - Windows 锁屏**一键解锁 / 自动解锁**（本地私密库安全保存、USB HID 物理键码输入）。
- **低延迟输入与控制稳健性**：
  - FCT v2 双通道控制隔离（可靠事件与不可靠高频鼠标移动分流 + QoS 优先级）；
  - 失焦/恢复与按键状态心跳对账，避免意外切回“仅观看”或卡键。
- **网络、编解码与多屏稳定性增强**：
  - **Windows 被控端 Session 0 双进程常驻架构**：`FarwingHostService`（`SYSTEM`）与 Session 0 常驻 `host-core`（`LocalService` + Service SID）分离，活跃会话由 `session-agent` 通过匿名共享内存 RingBuffer + 强 SDDL 管道热插拔承载采集/编码/音频；锁屏自动解锁、UAC、切换用户、注销重登、RDP↔控制台切换全程 **0 WebRTC 断线、0 ICE/DTLS 重协商**，切换期间冻结 GoogCC 码率估计并展示无打断过渡提示；
  - 保留虚拟网卡（VMware / Hyper-V / VirtualBox 等）ICE 候选与更稳健的 `Any` 地址回退；
  - TWCC RTCP MTU 自动分片、KCP 分片计数修复、RS-FEC 零分配与 x86_64 AVX2/SSSE3 SIMD 加速；
  - Windows DXVA D3D11.4 Fence 低延迟等待与无头 `ERROR_GEN_FAILURE (31)` 虚拟屏自动恢复。

## 快速开始

### 1. 部署自建服务端（Linux x86_64）
详见 [server/README.md](server/README.md)。运行 `farwing-server` 后打开 `https://<服务器>:8443/setup` 完成初始化，创建管理员与设备账号。

### 2. 安装客户端
- **macOS（Apple Silicon）**：下载 Release 中的 `vv-local-v<ver>-macos-aarch64.dmg`，拖入 `/Applications` 打开即可；如需本机被控，按界面指引授予“屏幕录制”与“辅助功能”权限。
- **Windows（x86_64）**：下载 `vv-local-v<ver>-windows-x86_64.exe` 直接运行（免安装；如需开机无人值守与锁屏控制，在「设置 → 后台服务与驱动」中安装后台服务）。

命令行用法（直连、被控、远程协助、多实例 profile）见 [docs/client-usage.md](docs/client-usage.md) 与 [docs/macos.md](docs/macos.md)。

## 从源码构建

### macOS 客户端（原生打包 `.app` + `.dmg`）
需要 macOS 13+、Xcode Command Line Tools、Rust stable（1.95+）与 Node.js（用于构建控制中心前端）：

```bash
./packaging/macos/package.sh --profile release
# 产物输出到 target/dist/Farwing.app 与 target/dist/vv-local-v<ver>-macos-<arch>.dmg
```

### Windows 客户端（Windows 原生或 macOS 交叉编译）
Windows 原生构建（需 MSVC、Windows SDK、CMake、NASM）：

```powershell
cargo build --release          # target\release\Farwing.exe
cargo dist                     # 打包发布版 EXE 到 target\dist\
```

在 macOS 上通过 `cargo-xwin` 交叉编译 Windows x86_64：

```bash
cargo xwin build --release --target x86_64-pc-windows-msvc --bin Farwing
```

### 服务端
服务端为独立 Cargo 工作区，详见 [server/README.md](server/README.md)。

## 驱动与 Windows 虚拟声卡（远程无声说明）

### 为什么部分 Windows 被控端远程没有声音？
与 Windows 自带 RDP 协议会在连接时临时注入 `Remote Audio` 虚拟音频设备不同，VV近程通过 **WASAPI Loopback** 采集远端系统正在播放的声音。如果被控端是 **云服务器 / 无显示器主机 / 未插耳机音箱的 Windows 主机**，系统缺少可用的默认音频播放设备（或 Windows Server 未启动 `Windows Audio` 服务），远端就无法产生音频流。

### 解决方法（二选一）

#### 方式一：安装免测试签名的第三方虚拟声卡（推荐，最简单）
直接安装已官方签名的 **VB-CABLE Virtual Audio Device**（个人免费，无需开启 Windows 测试签名模式）：
- **官方下载地址**：https://vb-audio.com/Cable/
- **安装步骤**：
  1. 下载并解压 `VBCABLE_Driver_Pack*.zip`，右键以**管理员身份**运行 `VBCABLE_Setup_x64.exe` 安装后重启系统。
  2. 打开 Windows「声音设置」，将默认输出（播放）设备设为 **`CABLE Input (VB-Audio Virtual Cable)`**。
  3. 若被控端为 **Windows Server**，还需在「服务（`services.msc`）」中将 **`Windows Audio`（`Audiosrv`）** 启动并设为「自动」。
  4. 重新连接后即可在主控端正常听到远端系统声音。

#### 方式二：自行编译并签名内置内核虚拟声卡驱动
虚拟显示、输入与内核虚拟声卡驱动源码位于 [`drivers/`](drivers/README.md)，硬件 ID 与接口定义见 [docs/dev/identity.md](docs/dev/identity.md)。仓库不附带预编译驱动，需自行通过 WDK 编译并使用代码签名证书签名后放入 `assets/drivers/` 重新构建客户端（自签名内核音频驱动需在被控端开启 `bcdedit /set testsigning on` 测试签名模式，详见 [drivers/README.md](drivers/README.md)）。

## 文档

- [客户端使用说明](docs/client-usage.md)
- [macOS 原生客户端（主控/被控/打包）](docs/macos.md)
- [验收测试计划](docs/acceptance-test-plan.md)
- [服务端部署与管理](server/README.md)；[网页端](docs/web-console.md)
- [Farwing Protocol 规范](docs/protocol/farwing-protocol.md) 与 [对端消息定义](docs/protocol/peer-messages.md)；[v2 设计记录](docs/protocol/v2-design.md)

## 许可与鸣谢

VV近程（`vv-local`）以 [AGPL-3.0-only](LICENSE) 发布。第三方代码及其派生部分保留各自许可，详见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。

感谢以下上游与开源项目：
- [Farwing](https://github.com/djkcyl/farwing)：本项目上游代码与核心协议架构基础。
- [SudoVDA](https://github.com/SudoMaker/SudoVDA) 与 [Microsoft Windows Driver Samples](https://github.com/microsoft/Windows-driver-samples)：虚拟显示与虚拟音频驱动基础。
- [FFmpeg](https://ffmpeg.org/)、[rav1d](https://github.com/memorysafety/rav1d) / dav1d、[Cisco OpenH264](licenses/openh264-algorithms.txt)：音视频编解码算法与硬件加速适配。
- [WebRTC](https://webrtc.googlesource.com/src/+/refs/branch-heads/5481/)、[WebRTC-rs](https://github.com/webrtc-rs/webrtc)、[goog_cc](https://github.com/kixelated/goog_cc)、Opus / [SpeexDSP](src/media/audio/COPYING.SpeexDSP)、[coturn](https://github.com/coturn/coturn)：实时传输、音频处理与中继基础。
- egui / [egui-directx11](https://github.com/NekomaruQwQ/egui-directx11)：原生渲染与界面基础。
