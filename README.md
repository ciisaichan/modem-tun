# modem-tun

An IP-over-Audio dial-up modem demo for macOS built in Rust. It reads real IP packets from native macOS `utun` virtual network interfaces, modulates them into Continuous-Phase FSK (CPFSK) audio over `BlackHole 2ch` (or any real audio device), and demodulates them back into network packets on the other end—complete with a Dear ImGui (Metal) oscilloscope, FFT spectrum analyzer, 2D demodulation constellation diagram, hardware-style modem LEDs, and a synthesized 90s dial-up handshake.

## Features

- **Dual Operating Topologies**:
  - **Single-Mac Loopback (`loopback`)**: Opens two real `utun` interfaces (`10.66.0.1 -> 10.66.0.2` and `10.66.1.1 -> 10.66.1.2`) with stateless IPv4 Loopback NAT so real `ping`, `nc`, and `curl` traffic genuinely traverses `utunA -> CPFSK Mod -> BlackHole 2ch (Ch 0) -> CPFSK Demod -> utunB` (and back on `Ch 1`) without macOS kernel `lo0` shortcutting.
  - **Two-Machine / Single-Endpoint Mode (`node`)**: Transparent `utun` endpoint (`--role caller` or `--role answerer`) supporting **Stereo Split** (virtual/AUX cable) and **FDD Mono** (non-overlapping dual-band frequencies for mono links or speakers + microphone over air).
- **8 Authentic Historical Bell & ITU-T PSTN Standards** (all strictly inside the **300–3400 Hz** telephone voiceband at 48 kHz):
  - `bell103` — **Bell 103 (1962)**: 300 bps FDD BFSK (`1070/1270 Hz` & `2025/2225 Hz`)
  - `v21` — **ITU-T V.21 (1964)**: 300 bps FDD BFSK (`980/1180 Hz` & `1650/1850 Hz`)
  - `bell202` — **Bell 202 (1976)**: 1200 bps BFSK (`1200/2200 Hz`, APRS / `minimodem 1200`)
  - `v22` — **ITU-T V.22 (1980)**: 1200 bps FDD 4-DPSK (600 Bd, `1200/2400 Hz`, RRC $\alpha=0.75$, 17-bit ITU scrambler)
  - `v22bis` — **ITU-T V.22bis (1984)**: 2400 bps FDD 16-QAM (600 Bd, `1200/2400 Hz`, RRC $\alpha=0.75$, 4×4 grid)
  - `v32-4800` — **ITU-T V.32 (4800)**: 4800 bps QPSK (2400 Bd, `1800 Hz`, RRC $\alpha=0.15$, 23-bit ITU scrambler)
  - `v29-9600` *(default)* — **ITU-T V.29 (1976)**: 9600 bps 16-Star QAM (2400 Bd, `1700 Hz`, 3-ring star constellation, 9-tap complex LMS equalizer)
  - `v32-9600` — **ITU-T V.32 (9600)**: 9600 bps 16-QAM (2400 Bd, `1800 Hz`, 4×4 square QAM, 9-tap complex LMS equalizer)
- **Dear ImGui Metal Cockpit**:
  - Hardware-style status LEDs (`PWR`, `OH`, `CD`, `TXD`, `RXD`, `ERR`).
  - Dual-channel live **Oscilloscope** (`Ch 0` / `Ch 1`).
  - Real-time 512-point **FFT Spectrum** (`0 - 24 kHz`) with active FSK tone frequency markers.
  - Real-time **Audio Demodulation Constellation Diagram** with ideal target crosshairs, Gray-code bit labels, phosphor-fading symbol trail, EVM / per-symbol coloring toggle, and live RMS EVM (%) readout.
  - Live **Packet Inspector** and English **System Event Log**.
  - Uses ImGui's built-in default font by default; supports `--fallback-font <PATH>` or `--system-font-fallback` to merge a system fallback font.
- **Extras**:
  - `--monitor`: Low-volume live speaker monitor with stereo panning (Node A left, Node B right).
  - Synthesized retro dial-up handshake (dial tone, DTMF, ringback, V.25 answer tone, negotiation warble).
  - `--virtual-wire`: Built-in 48 kHz channel simulator with a live **SNR (dB)** slider so you can watch the constellation diagram bloom into Gaussian clouds as noise increases.

## Quick Start

### 1. Build
```bash
cargo build --release
```

### 2. Try the GUI without `sudo` (Audio / DSP Dry-Run)
```bash
# Over BlackHole 2ch with audible speaker monitor:
./target/release/modem-tun loopback --no-tun --monitor

# Or using the built-in Virtual Wire simulator (try dragging the SNR slider!):
./target/release/modem-tun loopback --no-tun --virtual-wire --monitor
```
Click **Dial & Connect**, listen to the dial-up handshake, and click **Burst x4** to watch the oscilloscope, FFT tone peaks, constellation diagram, and packet inspector light up.

### 3. Full End-to-End IP over `BlackHole 2ch` on One Mac (`sudo`)
Ensure your Terminal app has macOS **Microphone** permission (*System Settings -> Privacy & Security -> Microphone*) so CoreAudio can capture from `BlackHole 2ch`.

```bash
sudo ./target/release/modem-tun loopback --monitor
```
Click **Dial & Connect**, then open another terminal:
```bash
# Real ICMP ping through audio:
ping -c 5 10.66.0.2

# Real HTTP over audio:
# Terminal 2 (server bound to Node B's utunB):
python3 -m http.server --bind 10.66.1.1 8080
# Terminal 3 (client talking to Node A's peer IP):
curl -v http://10.66.0.2:8080/

# Real TCP chat over audio:
# Terminal 2: nc -l 10.66.1.1 9000
# Terminal 3: nc 10.66.0.2 9000
```

### 4. Two-Machine Mode (Over Cable or Real Speakers + Microphone)
```bash
# Machine A (Caller):
sudo ./target/release/modem-tun node --role caller --duplex fdd-mono --preset v22bis --monitor

# Machine B (Answerer):
sudo ./target/release/modem-tun node --role answerer --duplex fdd-mono --preset v22bis --monitor
```

### 5. Optional System Font Fallback
```bash
./target/release/modem-tun loopback --no-tun --system-font-fallback
# Or specify an explicit font file:
./target/release/modem-tun loopback --no-tun --fallback-font "/System/Library/Fonts/Supplemental/Arial Unicode.ttf"
```

## Running Tests
```bash
cargo test
```
