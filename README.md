# `modem-tun` — Cross-Platform IP-over-Audio Dial-Up & Wideband Modem

A real-time Rust IP-over-Audio modem that routes live IPv4 packets (`ping`, HTTP, `nc`, SSH) through virtual TUN network interfaces and soundcards — supporting **8 authentic Bell / ITU-T historical PSTN standards** plus our original **80,000 bps `V.X1 HyperBand v1.0`** wideband 32-Cross QAM protocol, complete with live two-way acoustic handshakes and a retro 585 nm Amber Electroluminescent (EL) Dear ImGui Docking cockpit.

## Supported Platforms

| Platform | Virtual TUN Backend | Audio Backend | GPU GUI Backend |
| :--- | :--- | :--- | :--- |
| **macOS** | Native `PF_SYSTEM` `utun` (`sudo`) | CoreAudio (`cpal`) + `BlackHole 2ch` | Metal (`wgpu`) |
| **Windows** | Runtime-loaded [`wintun.dll`](https://www.wintun.net/) (Admin) | WASAPI (`cpal`, auto 44.1/48 kHz resampling) + `VB-Cable` | DX12 / Vulkan (`wgpu`) |
| **Linux** | Native `/dev/net/tun` (`sudo` or `CAP_NET_ADMIN`) | ALSA / PipeWire / PulseAudio (`cpal`, `f32`/`i16` + resampling) | Vulkan / OpenGL (`wgpu`) |

> **No Admin / No Virtual Cable?** Pass `--no-tun --virtual-wire` on any OS to run the full DSP, handshake, FFT, Oscilloscope, and Constellation Diagram in dry-run simulator mode!

---

## Supported Modem Protocols

| CLI `--preset` | Standard | Bitrate | Baud | Modulation | Occupied Band | Mono Speaker+Mic Mode |
| :--- | :--- | ---: | ---: | :--- | :--- | :--- |
| `bell103` | Bell 103 (1962) | 300 bps | 300 Bd | FDD BFSK | 1070/1270 & 2025/2225 Hz | `fdd-mono` (Full-Duplex) |
| `v21` | ITU-T V.21 (1964) | 300 bps | 300 Bd | FDD BFSK | 980/1180 & 1650/1850 Hz | `fdd-mono` (Full-Duplex) |
| `bell202` | Bell 202 (1976) | 1,200 bps | 1,200 Bd | AFSK | 1200 / 2200 Hz | `half-duplex-mono` |
| `v22` | ITU-T V.22 (1980) | 1,200 bps | 600 Bd | FDD 4-DPSK | 1200 & 2400 Hz | `fdd-mono` (Full-Duplex) |
| `v22bis` | ITU-T V.22bis (1984) | 2,400 bps | 600 Bd | FDD 16-QAM | 1200 & 2400 Hz | `fdd-mono` (Full-Duplex) |
| `v32-4800` | ITU-T V.32 (1984) | 4,800 bps | 2,400 Bd | QPSK | 420 – 3,180 Hz | `half-duplex-mono` |
| `v29-9600` | ITU-T V.29 (1976) | 9,600 bps | 2,400 Bd | 16-Star QAM | 320 – 3,080 Hz | `half-duplex-mono` |
| `v32-9600` | ITU-T V.32 (1984) | 9,600 bps | 2,400 Bd | 16-Square QAM | 420 – 3,180 Hz | `half-duplex-mono` |
| `vx1` | **V.X1 HyperBand v1.0** | **up to 80,000 bps** | **16,000 Bd** | **Adaptive 32-Cross QAM** | **1,400 – 19,800 Hz** (44.1 kHz safe) | `half-duplex-mono` |

---

## Building

```bash
cargo build --release
cargo test
```

Linux build prerequisites (Arch / Debian / Ubuntu):
- Arch Linux: `sudo pacman -S alsa-lib pkgconf`
- Debian / Ubuntu: `sudo apt install libasound2-dev pkg-config`

---

## Quick Start by Platform

### 1. Dry-Run Simulator (macOS / Windows / Linux, No Admin)
```bash
./target/release/modem-tun loopback --preset vx1 --no-tun --virtual-wire --monitor
```

### 2. macOS Single-Machine IP Loopback (`BlackHole 2ch`)
```bash
brew install blackhole-2ch
sudo ./target/release/modem-tun loopback --preset vx1 --monitor
```
Once `ONLINE`:
```bash
ping -c 5 10.66.0.2
python3 -m http.server --bind 10.66.1.1 8080
curl -v http://10.66.0.2:8080/
```

### 3. Windows Single-Machine IP Loopback (`wintun.dll` + `VB-Audio Virtual Cable`)
1. Download `wintun.dll` from [wintun.net](https://www.wintun.net/) (matching `amd64` / `arm64`) and place it next to `modem-tun.exe`.
2. Install [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (`CABLE Input` / `CABLE Output`).
3. Run in an **Administrator PowerShell**:
```powershell
.\target\release\modem-tun.exe loopback --preset vx1 --monitor
ping -n 5 10.66.0.2
```

### 4. Linux Single-Machine IP Loopback (`/dev/net/tun` + PipeWire / PulseAudio)
```bash
pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000
sudo ./target/release/modem-tun loopback --preset vx1 --monitor
# In GUI Control panel: Audio Out = modem_cable, Audio In = Monitor of modem_cable
ping -c 5 10.66.0.2
```

---

## Two-Device Real-Air Communication (Speakers + Microphone)

> **Critical OS Audio Setting**: Disable OS **Voice Isolation / Mic Noise Suppression / Acoustic Echo Cancellation** on both machines — voice DSP aggressively notches out modem tones!

### Option A — True Full-Duplex over Air (`FDD Mono`, Recommended First Test)
`Bell 103`, `V.21`, `V.22`, and `V.22bis` separate Caller and Answerer into non-overlapping frequency bands (`> 55 dB` FIR isolation):
```bash
# Machine B (Answerer — click DIAL first):
sudo ./target/release/modem-tun node --role answerer --preset v22bis --duplex fdd-mono --rx-agc

# Machine A (Caller — click DIAL second):
sudo ./target/release/modem-tun node --role caller --preset v22bis --duplex fdd-mono --rx-agc
```

### Option B — High-Speed Single-Band Acoustic (`Half-Duplex Mono`)
Uses **TX-mutes-RX Echo Blanking** (`--echo-blank-ms 260`) + **Carrier-Sense Turn-Taking** so neither machine demodulates its own speaker echo:
```bash
# Machine B (Answerer):
sudo ./target/release/modem-tun node --role answerer --preset vx1 --duplex half-duplex-mono --rx-agc

# Machine A (Caller):
sudo ./target/release/modem-tun node --role caller --preset vx1 --duplex half-duplex-mono --rx-agc
```

1. Select physical **Speakers** in `Audio Out (TX)` and **Microphone** in `Audio In (RX / Mic)` (or pass `--output-device` / `--input-device`).
2. Adjust speaker volume while watching the **RX dBFS VU Meter** (`-18` to `-4 dBFS`, no red clipping).
3. Once `ONLINE`, run `ping 10.66.0.2` from Machine A (Caller) to Machine B (Answerer)!
