# `modem-tun` — Cross-Platform IP-over-Audio Dial-Up & Wideband Modem

A real-time Rust IP-over-Audio modem that routes live IPv4 packets (`ping`, HTTP, `nc`, SSH) through virtual TUN network interfaces and soundcards — supporting **8 authentic Bell / ITU-T historical PSTN standards**, our original **80,000 bps `V.X1 HyperBand v1.0`** wideband 32-Cross QAM protocol, and our flagship **169.3 kbps net / 193.4 kbps raw `V.X2 HyperOFDM v2.0`** (512-pt DMT-OFDM + adaptive 1024-QAM + QC-LDPC + **Dynamic SRA**), complete with **PBFDAF-MDF Acoustic Echo Cancellation (AEC)** for 2-wire mono full-duplex, **ITU-T V.42 LAPM ARQ + V.42bis LZ77 compression**, a **Hayes / V.250 AT command interpreter**, live two-way acoustic handshakes, a retro 585 nm Amber Electroluminescent (EL) Dear ImGui Docking cockpit, and a production-ready **Headless CLI mode**.

## Supported Platforms

| Platform | Virtual TUN Backend | Audio Backend | GPU GUI Backend |
| :--- | :--- | :--- | :--- |
| **macOS** | Native `PF_SYSTEM` `utun` (`sudo`) | CoreAudio (`cpal`) + `BlackHole 2ch` | Metal (`wgpu`) |
| **Windows** | Runtime-loaded [`wintun.dll`](https://www.wintun.net/) (Admin) | WASAPI (`cpal`, auto 44.1/48 kHz resampling) + `VB-Cable` | DX12 / Vulkan (`wgpu`) |
| **Linux** | Native `/dev/net/tun` (`sudo` or `CAP_NET_ADMIN`) | ALSA / PipeWire / PulseAudio (`cpal`, `f32`/`i16` + resampling) | Vulkan / OpenGL / Headless CLI |

> **No Admin / No Virtual Cable?** Just launch `modem-tun`! When no virtual audio loopback cable is detected in Loopback mode, `modem-tun` automatically enables its built-in 48 kHz **Virtual Wire** simulator (with a clear notice) and falls back cleanly to dry-run mode if TUN creation is unprivileged — giving you live handshakes, FFT, Oscilloscope, Constellation, and AT Terminal out of the box.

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
cargo test --release
```

Linux build prerequisites (Arch / Debian / Ubuntu):
- Arch Linux: `sudo pacman -S alsa-lib pkgconf`
- Debian / Ubuntu: `sudo apt install libasound2-dev pkg-config`

---

## Quick Start

### 1. Out-of-the-Box GUI (Zero Flags, Any Desktop OS)

Simply double-click the release binary or run with **zero arguments**:

```bash
modem-tun
```

- **GUI opens by default** with full docking layout persistence stored in your user config directory (`~/.config/modem-tun/layout.ini` on macOS/Linux, `%APPDATA%\modem-tun\layout.ini` on Windows).
- **Automatic Virtual Wire fallback**: if you start in Loopback mode without a virtual audio cable installed (`BlackHole 2ch`, `VB-Cable`, or PipeWire `null-sink`), `modem-tun` automatically activates the built-in 48 kHz Virtual Wire channel simulator and displays an amber reminder banner in `Control`.
- **Full GUI configuration** inside the two-tab `Control` panel:
  - **`Modem` tab**: Preset (`Bell 103`..`V.X2 HyperOFDM`), Duplex (`Stereo Split`, `FDD Mono`, `Half-Duplex Mono`, `AEC Full-Duplex Mono`), TX/RX Audio Devices, live RX VU Meter, RX Gain & Soft AGC, Virtual Wire (`SNR`, `PSTN Filter`, `Room Echo`), Speaker Monitor, and Handshake Style.
  - **`Net & Link` tab**: Topology (`Loopback` / `Node`), Node Role (`Caller` / `Answerer`), `No TUN (Dry-Run)` & `Filter Mcast`, live-validated TUN IPv4 addresses (Node A & Node B), TUN MTU (`256..=1500` with 1-click `576` / `1500` presets), `V.42 ARQ`, `V.42bis`, `V.X2 SRA`, `Dial#`, and Hayes `S11` / `S7` timers.
- Click **`DIAL / CONNECT`**, then click **`Burst x4`** (or run `ping 10.66.0.2` when running with elevated TUN privileges) to watch live waveforms, FFT spectra, constellations, packet decoding, and AT Terminal output.
- Launching `modem-tun` on a machine with **no display or GPU** (e.g., Linux SSH / headless server) exits cleanly with a helpful diagnostic showing exact `--headless` and `--list-devices` commands rather than panicking.

### 2. Dry-Run Simulator CLI Shortcut (macOS / Windows / Linux, No Admin)

```bash
modem-tun loopback --preset vx2 --no-tun --virtual-wire --monitor
```

### 3. macOS Single-Machine IP Loopback (`BlackHole 2ch`)

```bash
brew install blackhole-2ch
sudo modem-tun loopback --preset vx2 --mtu 1500 --monitor
```
Once `ONLINE`:
```bash
ping -c 5 10.66.0.2
python3 -m http.server --bind 10.66.1.1 8080
curl -v http://10.66.0.2:8080/
```

### 4. Windows Single-Machine IP Loopback (`wintun.dll` + `VB-Audio Virtual Cable`)

1. Download `wintun.dll` from [wintun.net](https://www.wintun.net/) (matching `amd64` / `arm64`) and place it next to `modem-tun.exe`.
2. Install [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (`CABLE Input` / `CABLE Output`).
3. Run in an **Administrator PowerShell**:
```powershell
modem-tun.exe loopback --preset vx2 --mtu 1500 --monitor
ping -n 5 10.66.0.2
```

### 5. Linux Single-Machine IP Loopback (`/dev/net/tun` + PipeWire / PulseAudio)

```bash
pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000
sudo modem-tun loopback --preset vx2 --mtu 1500 --monitor
# In GUI Control -> Modem: Audio Out = modem_cable, Audio In = Monitor of modem_cable
ping -c 5 10.66.0.2
```

---

## Headless / Server / CLI Mode

For Linux servers, Raspberry Pi, SSH sessions, CI pipelines, and automated daemon deployments without a display or GPU, `modem-tun` provides a full-featured headless engine with zero extra dependencies:

### Discover Audio Devices

```bash
modem-tun --list-devices
```

Lists all **Output (TX)**, **Input (RX)**, and **Duplex** host audio devices, highlights the auto-recommended virtual loopback pair, or prints setup tips if no virtual cable is installed.

### Run Headless

```bash
# Zero-hardware dry-run DSP test (V.X2 HyperOFDM over Virtual Wire)
modem-tun --headless --preset vx2 --virtual-wire --no-tun --stats-interval 2

# Real TUN loopback on a headless Linux server with auto-redial
sudo modem-tun loopback --headless --preset vx2 --mtu 1500 --auto-redial --stats-interval 5

# Test 2-wire AEC Full-Duplex with simulated acoustic room echo (18 ms bulk delay)
modem-tun --headless --virtual-wire --no-tun --preset v32-9600 \
  --duplex aec-full-duplex-mono --room-echo --room-echo-delay-ms 18

# Single-node acoustic endpoint with explicit device names and RX AGC disabled
sudo modem-tun node --role answerer --headless --preset v22bis --duplex fdd-mono \
  --output-device "USB Audio" --input-device "USB Audio" --no-rx-agc --auto-redial

# Custom Loopback subnets and Hayes timers
sudo modem-tun loopback --headless --preset vx1 \
  --local-ip 10.77.0.1 --peer-ip 10.77.0.2 \
  --node-b-local-ip 10.77.1.1 --node-b-peer-ip 10.77.1.2 \
  --dtmf-ms 75 --carrier-wait-secs 20
```

### Headless CLI Options

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--list-devices` | `false` | Enumerate Output (TX), Input (RX), and Duplex audio devices and exit `0` |
| `--headless` | `false` | Run without GUI; prints startup banner, link transitions, and rich telemetry |
| `--stats-interval <SECS>` | `5` | Periodic telemetry print interval in seconds (`0` disables periodic lines) |
| `--auto-redial` | `false` | Automatically wait 3 s and redial whenever the link enters `NO CARRIER` |
| `--no-stdin` | `false` | Disable interactive stdin command reader (daemon EOF is also handled cleanly) |
| `--room-echo` | `false` | Enable Virtual Wire multi-tap acoustic room echo simulator (for AEC testing) |
| `--room-echo-delay-ms <0..=80>` | `18.0` | Bulk echo delay in ms for Virtual Wire Room Echo |
| `--no-rx-agc` | `false` | Explicitly disable automatic soft RX AGC (otherwise auto-enabled in `node` mode) |
| `--dtmf-ms <40..=200>` | `68` | Hayes `S11` DTMF tone duration in milliseconds |
| `--carrier-wait-secs <3..=90>` | `15` | Hayes `S7` carrier wait timeout in seconds |

### Interactive Stdin AT & Control Console

While `--headless` is running interactively (unless `--no-stdin` is passed), type commands directly on stdin — or pipe commands in scripts:

- **Control shortcuts**: `status`, `test`, `burst`, `redial` / `dial`, `hangup`, `devices`, `help` / `?`, `quit` / `exit`
- **Hayes / V.250 AT commands** (any line starting with `AT`): `AT`, `ATI0`..`ATI6` (live USRobotics-style link diagnostics), `AT&V` (active profile), `AT+MS=VX2`, `AT+DUP=AEC`, `AT+SRA=1`, `AT&Q5 %C1`, `ATS11=68`, `ATDT 1145141919`, `ATH`
- **Daemon-safe EOF**: when launched under `systemd`, `nohup`, or `< /dev/null`, stdin EOF exits only the reader thread silently without interrupting the modem.
- **Clean Signal Teardown**: pressing `Ctrl+C` (`SIGINT`), sending `SIGTERM` (Unix), or closing the Windows console triggers graceful `hang_up()`, prints final packet/error counters, and tears down TUN interfaces/routes cleanly before exiting `0`.

---

## Two-Device Real-Air Communication (Speakers + Microphone)

> **Critical OS Audio Setting**: Disable OS **Voice Isolation / Mic Noise Suppression / Acoustic Echo Cancellation** on both machines — voice DSP aggressively notches out modem tones!

### Option A — True Full-Duplex over Air (`FDD Mono`, Recommended First Test)
`Bell 103`, `V.21`, `V.22`, and `V.22bis` separate Caller and Answerer into non-overlapping frequency bands (`> 55 dB` FIR isolation):
```bash
# Machine B (Answerer — click DIAL first):
sudo modem-tun node --role answerer --preset v22bis --duplex fdd-mono

# Machine A (Caller — click DIAL second):
sudo modem-tun node --role caller --preset v22bis --duplex fdd-mono
```

### Option B — High-Speed Single-Band Acoustic (`Half-Duplex Mono`)
Uses **TX-mutes-RX Echo Blanking** (`--echo-blank-ms 260`) + **Carrier-Sense Turn-Taking** so neither machine demodulates its own speaker echo:
```bash
# Machine B (Answerer):
sudo modem-tun node --role answerer --preset vx2 --duplex half-duplex-mono

# Machine A (Caller):
sudo modem-tun node --role caller --preset vx2 --duplex half-duplex-mono
```

### Option C — True 2-Wire Full-Duplex over Air (`AEC Full-Duplex Mono`)
Runs **PBFDAF-MDF Adaptive Acoustic Echo Cancellation** with alternating `EC-TRN` calibration so both endpoints transmit simultaneously on one mono channel:
```bash
# Machine B (Answerer):
sudo modem-tun node --role answerer --preset vx2 --duplex aec-full-duplex-mono

# Machine A (Caller):
sudo modem-tun node --role caller --preset vx2 --duplex aec-full-duplex-mono
```

1. Select physical **Speakers** in `Audio Out (TX)` and **Microphone** in `Audio In (RX / Mic)` (or pass `--output-device` / `--input-device`). *(Note: Soft RX AGC is enabled automatically in `node` mode; pass `--no-rx-agc` to manage gain manually.)*
2. Adjust speaker volume while watching the **RX dBFS VU Meter** (`-18` to `-4 dBFS`, no red clipping).
3. Once `ONLINE`, run `ping 10.66.0.2` from Machine A (Caller) to Machine B (Answerer)!
