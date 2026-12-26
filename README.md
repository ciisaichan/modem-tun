# modem-tun

English | [简体中文](README.zh-CN.md)

A real-time Rust **IP-over-Audio** dial-up & wideband modem that routes live IPv4 packets (`ping`, HTTP, `nc`, SSH) through virtual TUN interfaces and soundcards — supporting 8 authentic Bell / ITU-T historical standards plus custom wideband `V.X1` / `V.X2` protocols, with a retro Amber EL Dear ImGui cockpit and a headless CLI mode.

<!-- Demo Video: drag and drop your recorded .mp4 directly here in GitHub's editor -->
> **Demo Video** *(Placeholder — coming soon)*

![modem-tun Cockpit](docs/cockpit-vx2.png)

> [!IMPORTANT]
> **Principle & Educational Demonstration Only**: This project is built to demonstrate modem modulation, acoustic handshakes, and IP-over-audio networking principles. Although the 8 historical standards strictly follow Bell / ITU-T physical-layer specifications (carriers, baud rates, constellations, differential phase tables, and scramblers), `modem-tun` uses burst packet framing over IPv4 TUN rather than continuous PSTN hardware UART/line state machines and **is not guaranteed to interoperate with real hardware PSTN modems**.

## Features

- **10 Modulation Standards (`300 bps` – `169.3 kbps`)**: 8 historical Bell / ITU-T voiceband presets (`Bell 103` through `V.32 9600`) plus wideband `V.X1 HyperBand` (80k 32-Cross QAM) and `V.X2 HyperOFDM` (169.3k net DMT-OFDM 1024-QAM + QC-LDPC + Dynamic SRA).
- **Live Acoustic Handshakes & Audio Modes**: Era-specific DTMF + handshake tones; supports `Stereo Split` (4-wire), `FDD Mono`, `Half-Duplex Mono`, and 2-wire simultaneous `AEC Full-Duplex Mono` (PBFDAF-MDF).
- **Link Layer & Hayes AT**: Toggleable `V.42` LAPM ARQ, `V.42bis` LZ77 compression, and an interactive Hayes / V.250 `AT` terminal (`ATDT`, `ATH`, `ATI6`, `AT&V`, `AT+MS`, `AT+SRA`).
- **Out-of-the-Box GUI & Headless CLI**: Zero-flag launch opens the dockable GUI (auto-activates the built-in Virtual Wire simulator with a notice when no virtual audio cable is installed); `--headless` provides full server/CLI operation with `--list-devices`, interactive stdin AT/commands, and clean `Ctrl+C`/`SIGTERM` TUN teardown.
- **Cross-Platform**: Native TUN and audio support on **macOS** (`utun` + CoreAudio), **Windows** (`wintun.dll` + WASAPI), and **Linux** (`/dev/net/tun` + ALSA/PipeWire/PulseAudio).

## Supported Protocols

| `--preset` | Standard | Speed | Modulation | Band |
| :--- | :--- | ---: | :--- | :--- |
| `bell103` | Bell 103 (1962) | 300 bps | FDD BFSK | 1070–2225 Hz |
| `v21` | ITU-T V.21 (1964) | 300 bps | FDD BFSK | 980–1850 Hz |
| `bell202` | Bell 202 (1976) | 1,200 bps | AFSK | 1200 / 2200 Hz |
| `v22` | ITU-T V.22 (1980) | 1,200 bps | FDD 4-DPSK | 1200 & 2400 Hz |
| `v22bis` | ITU-T V.22bis (1984) | 2,400 bps | FDD 16-QAM | 1200 & 2400 Hz |
| `v32-4800` | ITU-T V.32 (1984) | 4,800 bps | QPSK | 420–3180 Hz |
| `v29-9600` | ITU-T V.29 (1976) | 9,600 bps | 16-Star QAM | 320–3080 Hz |
| `v32-9600` | ITU-T V.32 (1984) | 9,600 bps | 16-Square QAM | 420–3180 Hz |
| `vx1` | V.X1 HyperBand v1.0 | up to 80 kbps | Adaptive 32-Cross QAM | 0.8–19.2 kHz |
| `vx2` | V.X2 HyperOFDM v2.0 | up to 169.3 kbps net | 512-pt DMT-OFDM 1024-QAM + LDPC + SRA | 0.4–21.7 kHz |

## Connection Modes

### 1. Single-Machine Loopback Mode

Runs both Caller (`Node A`) and Answerer (`Node B`) on one computer using two virtual TUN interfaces with built-in stateless Loopback NAT (`10.66.0.x <-> 10.66.1.x`) so traffic genuinely traverses the audio path instead of short-circuiting through the OS kernel.

```mermaid
flowchart LR
  App["App / ping 10.66.0.2"] <--> TunA["TUN A (10.66.0.1 -> 10.66.0.2)"]
  TunA <--> ModA["Node A Modem (Caller: TX Ch0 / RX Ch1)"]
  ModA <==>|"Virtual Audio Cable or Built-in Virtual Wire"| ModB["Node B Modem (Answerer: TX Ch1 / RX Ch0)"]
  ModB <--> Nat["Loopback NAT (10.66.0.x <-> 10.66.1.x)"]
  Nat <--> TunB["TUN B (10.66.1.1 -> 10.66.1.2)"]
  TunB <--> Srv["Local Server (10.66.1.1:8080)"]
```

### 2. Two-Machine Node Mode

Runs one independent modem endpoint per machine (`Caller` and `Answerer`) linked over a physical 3.5 mm audio cable or over-the-air speakers and microphones.

```mermaid
flowchart LR
  subgraph HostA["Machine A (Caller)"]
    AppA["App / ping 10.66.0.2"] <--> Tun1["TUN (10.66.0.1 -> 10.66.0.2)"]
    Tun1 <--> NodeA["modem-tun (Node: Caller)"]
    NodeA <--> AudioA["Audio Out / Mic In"]
  end
  AudioA <==>|"3.5mm Audio Cable or Acoustic Air (FDD / Half-Duplex / AEC / Stereo)"| AudioB
  subgraph HostB["Machine B (Answerer)"]
    AudioB["Mic In / Audio Out"] <--> NodeB["modem-tun (Node: Answerer)"]
    NodeB <--> Tun2["TUN (10.66.0.2 -> 10.66.0.1)"]
    Tun2 <--> AppB["Server / ping 10.66.0.1"]
  end
```

## Download

Prebuilt binaries for **Windows (`x86_64`)**, **Linux (`x86_64`)**, and **macOS (`arm64`)** are built automatically via GitHub Actions and published on the **Releases** page.

## Quick Start

### 1. Zero-Config GUI (Instant Demo)

Double-click the binary or run:

```bash
modem-tun
```

- Opens GUI mode by default (no admin privileges or virtual audio cable required to try DSP).
- If no virtual audio cable is detected in Loopback mode, `modem-tun` automatically enables its built-in **Virtual Wire** simulator with an amber notice in `Control`.
- Configure Preset, Duplex, Audio Devices, Virtual Wire (`SNR` / `PSTN` / `Room Echo`), Topology (`Loopback` / `Node`), Role (`Caller` / `Answerer`), TUN IPs, and MTU directly in **`Control -> Modem`** and **`Control -> Net & Link`**.
- Click **`DIAL / CONNECT`**, then click **`Burst x4`** to inspect live waveforms, FFT spectrum, constellation diagram, and decoded frames.

### 2. Real IPv4 Traffic (Single-Machine Loopback)

Requires elevated privileges to create virtual TUN interfaces plus a virtual loopback audio cable:

- **macOS**: `brew install blackhole-2ch` → `sudo modem-tun`
- **Windows**: Download [`wintun.dll`](https://www.wintun.net/) next to `modem-tun.exe` + install [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) → run `modem-tun.exe` in **Administrator PowerShell**
- **Linux**: `pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000` → `sudo modem-tun` (select `modem_cable` / `Monitor of modem_cable`)

Once **`ONLINE`**:

```bash
ping -c 5 10.66.0.2
python3 -m http.server --bind 10.66.1.1 8080
curl http://10.66.0.2:8080/
```

### 3. Two-Machine Node Mode

> [!TIP]
> Disable OS **Voice Isolation / Mic Noise Suppression / Acoustic Echo Cancellation** on both machines — voice filters aggressively notch out modem tones.

Switch **Mode** to **`Node`** in **`Control -> Net & Link`** (Machine B as **`Answerer`**, Machine A as **`Caller`**), choose **`FDD Mono`** (for `Bell 103`–`V.22bis`), **`Half-Duplex Mono`**, or **`AEC Full-Duplex Mono`** (for `V.32` / `V.X1` / `V.X2`), click **`DIAL / CONNECT`** on the Answerer first, then the Caller.

### 4. Headless / Server CLI Mode

```bash
# List host audio devices
modem-tun --list-devices

# Dry-run V.X2 over Virtual Wire (no GUI, no sudo)
modem-tun --headless --preset vx2 --virtual-wire --no-tun

# Headless TUN loopback with auto-redial
sudo modem-tun loopback --headless --preset vx2 --mtu 1500 --auto-redial
```

While running interactively, type **`AT`** commands (`ATI6`, `AT&V`, `AT+MS=VX2`, `ATDT 1145141919`, `ATH`) or shortcuts (`status`, `test`, `burst`, `redial`, `hangup`, `quit`) directly into stdin. Pressing `Ctrl+C` or sending `SIGTERM` cleanly hangs up and removes TUN routes.

## Build from Source

### Prerequisites

- Rust 1.85+ (`rustup update stable`)
- C/C++ compiler toolchain (required by `imgui-sys`):
  - **Windows**: Visual Studio Build Tools (MSVC)
  - **macOS**: Xcode Command Line Tools (`xcode-select --install`)
  - **Linux (Debian / Ubuntu)**:
    ```bash
    sudo apt-get install build-essential pkg-config libasound2-dev \
      libx11-dev libxcursor-dev libxrandr-dev libxi-dev libxkbcommon-dev libwayland-dev
    ```
  - **Linux (Arch)**: `sudo pacman -S base-devel pkgconf alsa-lib`

### Compile & Test

```bash
cargo run --release
cargo test --release -- --test-threads=4
```

## License & Acknowledgements

Licensed under the [MIT License](LICENSE).

- Created by **ciisaichan** with **Gemini Neon**.
- Physical-layer parameters referenced from Bell 103/202 and ITU-T V.21 / V.22 / V.22bis / V.29 / V.32 / V.42 / V.42bis / V.8 / V.34 recommendations.
- Built with [imgui-rs](https://github.com/imgui-rs/imgui-rs), [wgpu](https://github.com/gfx-rs/wgpu), [cpal](https://github.com/RustAudio/cpal), [rustfft](https://github.com/ejmahler/RustFFT), and [Wintun](https://www.wintun.net/).
