# modem-tun

[English](README.md) | 简体中文

使用 Rust 编写的实时 **IP-over-Audio** 拨号与宽带调制解调器：将真实 IPv4 数据包（`ping`、HTTP、`nc`、SSH）通过虚拟 TUN 网卡与声卡调制成音频信号传输，内置 8 种经典 Bell / ITU-T 历史标准与自研宽带协议 `V.X1` / `V.X2`，提供复古琥珀 EL 风格 Dear ImGui 停靠界面与完整 Headless 命令行模式。



https://github.com/user-attachments/assets/32371018-92c3-4cb0-a819-8c5d0ffc76bc



![modem-tun 主界面](docs/cockpit-vx2.png)

> [!IMPORTANT]
> **原理演示声明**：本项目以展示调制解调原理、声学握手过程及音频承载 IP 网络的实验演示为主。虽然 8 种历史协议在载波频率、波特率、星座图、差分相位表与加扰多项式上严格参考 Bell / ITU-T 原始文档实现，但链路层采用适配 IPv4 TUN 的突发封包帧结构，而非传统电话网硬件 UART/持续载波状态机，因此**不一定能与现实中的真实硬件调制解调器直接互通**。

## 主要功能

- **10 种调制协议（`300 bps` – `169.3 kbps`）**：涵盖 8 种经典窄带标准（`Bell 103` 至 `V.32 9600`），以及自研宽带 `V.X1 HyperBand`（80k 32-Cross QAM）与 `V.X2 HyperOFDM`（169.3k 净速率 DMT-OFDM 1024-QAM + QC-LDPC + 动态 SRA）。
- **实时声学握手与多信道模式**：支持多国家/地区拨号与回铃音（`AT+GCI`）及旋转脉冲拨号（`ATDP`）；提供 `Stereo Split`、`FDD Mono`、`Half-Duplex Mono` 与实验性 `AEC Full-Duplex Mono`（PBFDAF-MDF），内置 RX 直流偏移消除及 Virtual Wire `PSTN` / `G.711 VoIP`（8 kHz μ-law）信道仿真。
- **链路层、配置持久化与 Hayes AT**：可开关 `V.42` LAPM 重传纠错（支持优雅 `DISC` 远端挂断）与 `V.42bis` LZ77 压缩；内置 Hayes / V.250 `AT` 终端（`ATDT`、`ATDP`、`ATH`、`ATI6`、`AT+GCI`、`AT&V`、`AT&W` 配置持久化、`AT+MS`、`AT+SRA`），并支持 `--at-tcp` 与 Unix `--pty` 外部串口/网络 AT 控制。
- **解耦音频传输、GUI 与无头模式**：零参数启动默认进入可自由停靠的 GUI（无虚拟声卡时自动启用内置 `Virtual Wire`）；`--headless` 完整支持免声卡 UDP PCM（`--audio-udp-bind`/`--audio-udp-peer`/`--udp-g711`）、外部音频管道（`--audio-exec`）、立体声 WAV 录音（`--record-wav`）、`--list-devices` 及 `Ctrl+C`/`SIGTERM` 优雅释放网卡。
- **跨平台支持**：原生适配 **macOS**（`utun` + CoreAudio）、**Windows**（`wintun.dll` + WASAPI）与 **Linux**（`/dev/net/tun` + ALSA/PipeWire/PulseAudio）。

## 支持协议一览

| `--preset` | 标准 | 速率 | 调制方式 | 占用频段 |
| :--- | :--- | ---: | :--- | :--- |
| `bell103` | Bell 103 (1962) | 300 bps | FDD BFSK | 1070–2225 Hz |
| `v21` | ITU-T V.21 (1964) | 300 bps | FDD BFSK | 980–1850 Hz |
| `bell202` | Bell 202 (1976) | 1,200 bps | AFSK | 1200 / 2200 Hz |
| `v22` | ITU-T V.22 (1980) | 1,200 bps | FDD 4-DPSK | 1200 & 2400 Hz |
| `v22bis` | ITU-T V.22bis (1984) | 2,400 bps | FDD 16-QAM | 1200 & 2400 Hz |
| `v32-4800` | ITU-T V.32 (1984) | 4,800 bps | QPSK | 420–3180 Hz |
| `v29-9600` | ITU-T V.29 (1976) | 9,600 bps | 16-Star QAM | 320–3080 Hz |
| `v32-9600` | ITU-T V.32 (1984) | 9,600 bps | 16-Square QAM | 420–3180 Hz |
| `vx1` | V.X1 HyperBand v1.0 | 最高 80 kbps | 自适应 32-Cross QAM | 0.8–19.2 kHz |
| `vx2` | V.X2 HyperOFDM v2.0 | 最高 169.3 kbps 净速 | 512 点 DMT-OFDM 1024-QAM + LDPC + SRA | 0.4–21.7 kHz |

## 连接方式示意

### 1. 单机 Loopback 回环模式

在同一台电脑上同时运行主叫（`Node A`）与被叫（`Node B`），创建两张虚拟 TUN 网卡并通过内置无状态 Loopback NAT（`10.66.0.x <-> 10.66.1.x`）避免系统内核短路直连，使真实网络流量完整经过音频调制与解调链路。

```mermaid
flowchart LR
  App["本机应用 / ping 10.66.0.2"] <--> TunA["TUN A (10.66.0.1 -> 10.66.0.2)"]
  TunA <--> ModA["Node A 调制解调器 (主叫: TX Ch0 / RX Ch1)"]
  ModA <==>|"虚拟声卡回环 或 内置 Virtual Wire"| ModB["Node B 调制解调器 (被叫: TX Ch1 / RX Ch0)"]
  ModB <--> Nat["Loopback NAT (10.66.0.x <-> 10.66.1.x)"]
  Nat <--> TunB["TUN B (10.66.1.1 -> 10.66.1.2)"]
  TunB <--> Srv["本机服务端 (10.66.1.1:8080)"]
```

### 2. 双机 Node 独立节点模式

两台设备各自运行一个独立节点（一台设为 `Caller` 主叫，另一台设为 `Answerer` 被叫），通过 3.5 mm 音频对录线或扬声器与麦克风隔空进行真实 IP 通讯。

```mermaid
flowchart LR
  subgraph HostA["设备 A (Caller 主叫)"]
    AppA["应用 / ping 10.66.0.2"] <--> Tun1["TUN (10.66.0.1 -> 10.66.0.2)"]
    Tun1 <--> NodeA["modem-tun (Node: Caller)"]
    NodeA <--> AudioA["扬声器输出 / 麦克风输入"]
  end
  AudioA <==>|"3.5mm 音频线 或 空气声波 (FDD / 半双工 / 立体声 / 实验性 AEC)"| AudioB
  subgraph HostB["设备 B (Answerer 被叫)"]
    AudioB["麦克风输入 / 扬声器输出"] <--> NodeB["modem-tun (Node: Answerer)"]
    NodeB <--> Tun2["TUN (10.66.0.2 -> 10.66.0.1)"]
    Tun2 <--> AppB["服务端 / ping 10.66.0.1"]
  end
```

## 下载预编译程序

**Windows（`x86_64`）**、**Linux（`x86_64`）** 与 **macOS（`arm64`）** 的可执行文件由 GitHub Actions 自动编译，可在仓库 **Releases** 页面直接下载对应平台压缩包。

## 快速开始

### 1. 零配置开箱体验（默认 GUI）

直接双击可执行文件或命令行运行：

```bash
modem-tun
```

- 默认直接启动 GUI 界面，无需管理员权限或虚拟声卡即可完整体验 DSP 与可视化。
- 若 Loopback 模式下未检测到虚拟声卡，程序会自动启用内置 **Virtual Wire** 仿真信道并在 `Control` 顶部显示提示条。
- 协议预设、双工模式、音频设备、Virtual Wire（`SNR` / `PSTN` / `G.711 VoIP` / `Room Echo`）、拓扑（`Loopback` / `Node`）、角色（`Caller` / `Answerer`）、TUN IP、MTU、区域拨号音/脉冲拨号及 **`Save`/`Reset`** 配置保存均可在 **`Control -> Modem`** 与 **`Control -> Net & Link`** 中直接调整。
- 点击 **`DIAL / CONNECT`** 握手上线后，点击 **`Burst x4`** 即可观察实时示波器、FFT 频谱、星座图与解码报文。

### 2. 单机真实 IP 回环（Loopback + 虚拟声卡）

需要管理员权限创建虚拟网卡，并安装系统虚拟声卡：

- **macOS**：`brew install blackhole-2ch` → `sudo modem-tun`
- **Windows**：从 [wintun.net](https://www.wintun.net/) 下载对应架构 `wintun.dll` 放到 `modem-tun.exe` 同目录，安装 [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) → 在**管理员 PowerShell** 中运行 `modem-tun.exe`
- **Linux**：`pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000` → `sudo modem-tun`（音频选择 `modem_cable` 与 `Monitor of modem_cable`）

状态变为 **`ONLINE`** 后即可直接通网测试：

```bash
ping -c 5 10.66.0.2
python3 -m http.server --bind 10.66.1.1 8080
curl http://10.66.0.2:8080/
```

### 3. 双机节点通讯（Node 模式）

> [!TIP]
> 隔空扬声器/麦克风实测前，请关闭两端系统的**语音隔离 / 麦克风降噪 / 系统回声消除**，否则系统语音滤波会直接滤掉调制解调器信号。

在 **`Control -> Net & Link`** 中将 Mode 切换为 **`Node`**（设备 B 选 **`Answerer`**，设备 A 选 **`Caller`**），选择 **`FDD Mono`**（`Bell 103`–`V.22bis`）、**`Half-Duplex Mono`** 或 **`AEC Full-Duplex Mono`**（实验性功能，`V.32` / `V.X1` / `V.X2`），先点击被叫端 **`DIAL / CONNECT`**，再点击主叫端即可建链。

### 4. 无头服务器 / CLI 模式（Headless）

```bash
# 查看本机可用音频设备名称
modem-tun --list-devices

# 无界面零硬件体验 V.X2（Virtual Wire 仿真）
modem-tun --headless --preset vx2 --virtual-wire --no-tun

# 无头 Linux 服务器真实 TUN 回环 + 断线自动重拨 + 立体声 WAV 录音
sudo modem-tun loopback --headless --preset vx2 --mtu 1500 --auto-redial --record-wav session.wav

# 免声卡双进程 UDP PCM 互联（可加 --udp-g711 启用 8 kHz VoIP）+ TCP AT 远控
modem-tun node --role answerer --headless --no-tun --audio-udp-bind 127.0.0.1:19402 --audio-udp-peer 127.0.0.1:19401 --no-stdin
modem-tun node --role caller --headless --no-tun --audio-udp-bind 127.0.0.1:19401 --audio-udp-peer 127.0.0.1:19402 --at-tcp 127.0.0.1:2323

# 桥接外部 48 kHz s16le PCM 进程（SIP/ffmpeg/SDR）或暴露 Unix PTY 虚拟串口
modem-tun --headless --no-tun --audio-exec "./pcm-bridge" --pty /tmp/ttyModem0
```

交互终端中（或通过 `--at-tcp` / `--pty`）可直接发送 **`AT`** 指令（如 `ATI6`、`AT&V`、`AT&W`、`AT+GCI=26`、`AT+MS=VX2`、`ATDT 1145141919`、`ATDP 555,1234`、`ATH`）或 stdin 快捷命令（`status`、`test`、`burst`、`redial`、`hangup`、`quit`）；按 `Ctrl+C` 或发送 `SIGTERM` 会优雅挂断并自动清理虚拟网卡路由。

## 从源码编译

### 环境要求

- Rust 1.85 及以上版本（`rustup update stable`）
- C/C++ 编译工具链（`imgui-sys` 编译需要）：
  - **Windows**：Visual Studio Build Tools（MSVC）
  - **macOS**：Xcode Command Line Tools（`xcode-select --install`）
  - **Linux（Debian / Ubuntu）**：
    ```bash
    sudo apt-get install build-essential pkg-config libasound2-dev \
      libx11-dev libxcursor-dev libxrandr-dev libxi-dev libxkbcommon-dev libwayland-dev
    ```
  - **Linux（Arch）**：`sudo pacman -S base-devel pkgconf alsa-lib`

### 编译与测试

```bash
cargo run --release
cargo test --release -- --test-threads=4
```

## 开源协议与致谢

本项目基于 [MIT License](LICENSE) 开源。

- 作者与协作者：**ciisaichan** & **Gemini Neon**。
- 物理层标准参数参考 Bell 103/202 与 ITU-T V.21 / V.22 / V.22bis / V.29 / V.32 / V.42 / V.42bis / V.8 / V.34 建议书。
- 界面与底层能力基于 [imgui-rs](https://github.com/imgui-rs/imgui-rs)、[wgpu](https://github.com/gfx-rs/wgpu)、[cpal](https://github.com/RustAudio/cpal)、[rustfft](https://github.com/ejmahler/RustFFT) 与 [Wintun](https://www.wintun.net/) 构建。
