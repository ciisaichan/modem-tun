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
| `v32-9600` | ITU-T V.32 (1984) | 9,600 bps | 2,400 Bd | 16-Square QAM | 420 – 3,180 Hz | `half-duplex-mono` / `aec-full-duplex-mono` |
| `vx1` | **V.X1 HyperBand v1.0** | **up to 80,000 bps** | **16,000 Bd** | **Adaptive 32-Cross QAM** | **800 – 19,200 Hz** (44.1 kHz safe) | `half-duplex-mono` / `aec-full-duplex-mono` |
| `vx2` | **V.X2 HyperOFDM v2.0** | **up to 169.3k net / 193.4k raw** | **512-pt DMT-OFDM** | **Adaptive 1024-QAM + QC-LDPC + SRA** | **375 – 21,656 Hz** | `half-duplex-mono` / `aec-full-duplex-mono` |

---

## Design Philosophy: Historical Authenticity First (原汁原味协议哲学)

Even though `modem-tun` is designed for IP-over-Audio experimentation rather than PSTN hardware interoperability, all **8 historical standards** (`Bell 103`, `V.21`, `Bell 202`, `V.22`, `V.22bis`, `V.29`, `V.32 4800`, `V.32 9600`) adhere to three strict rules:

1. **Strict Layer-1 Physical Fidelity**: Carrier frequencies, baud rates, bitrates, RRC pulse-shaping rolloff ($\alpha$), constellation geometry, ITU-T differential phase tables (`Table 1/V.22`, `Table 1/V.29`), and self-synchronizing scrambler polynomials (`V.22 1+x^-14+x^-17`, `V.29 / V.32 GPC 1+x^-18+x^-23`, `V.32 GPA 1+x^-5+x^-23`) follow the original Bell / ITU-T recommendations strictly within the `300–3400 Hz` telephone voiceband.
2. **Zero Contamination from Modern Extensions in Normal Mode**: In standard modes (`StereoSplit` / `FddMono`), modern wideband or acoustic features — `V.X1` 160-symbol Cholesky `T/2`-FFE+DFE, `V.X2` OFDM/LDPC/SRA, `PBFDAF-MDF AEC`, and loopback `SoftAgc` — are completely bypassed so historical protocols execute their pure legacy DSP path at full theoretical wire speed.
3. **Transparent, Toggleable IP-over-Audio Adaptations**:
   - **Packet Framing**: Uses lightweight per-packet burst sync + 4-byte header + CRC-32 framing instead of continuous idle-carrier UART/HDLC bitstreams so IPv4 packets transfer cleanly without wasting silent audio.
   - **V.42 LAPM + V.42bis**: Modeled on authentic 1988/1990 ITU-T error-control & compression layers (using a zero-expansion LZ77 codec in place of BTLZ/LZW), adding `< 0.7%` wire overhead when clean and toggleable off at any time (`AT&Q0` / `AT%C0`, UI checkboxes, or `--no-v42 --no-v42bis`) for raw unbuffered physical-layer operation.
   - **V.29 Default Handshake**: `HandshakeStyle::Auto` pairs `V.29 9600` with the iconic `V.8 + V.34` handshake audio for nostalgic default UX (while `V.22/V.22bis`, `V.32`, and `Bell 103/V.21/Bell 202` use their era-specific tones); set `HandshakeStyle::Off` or switch standards as desired.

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
