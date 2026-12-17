# Setup Guide — macOS, Ubuntu, and openSUSE

This guide covers building and running **BYBIT-BTC-Strategy-Lab** locally on **macOS**, **Ubuntu**, and **openSUSE**.

---

## 1. Prerequisites

### macOS
1. Install Xcode Command Line Tools:
   ```bash
   xcode-select --install
   ```
2. Install Rust (`rustup` + `cargo`):
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   ```

### Ubuntu (22.04 / 24.04+)
1. Install build tools, OpenSSL headers, and `pkg-config`:
   ```bash
   sudo apt-get update
   sudo apt-get install -y build-essential pkg-config libssl-dev git curl
   ```
2. Install Rust (`rustup` + `cargo`):
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   ```

### openSUSE (Tumbleweed / Leap)
1. Install C/C++ build pattern, OpenSSL headers, and `pkg-config`:
   ```bash
   sudo zypper refresh
   sudo zypper install -y -t pattern devel_basis
   sudo zypper install -y pkg-config libopenssl-devel git curl
   ```
2. Install Rust (`rustup` + `cargo`):
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   ```

---

## 2. Clone & Verify Build

```bash
git clone https://github.com/ProperProperProper/BYBIT-BTC-Strategy-Lab.git
cd BYBIT-BTC-Strategy-Lab

# Check compilation across all workspace targets
cargo check --workspace --all-targets

# Run the workspace test suite
cargo test --workspace
```

---

## 3. Run the Paper Bot & Web Dashboard

Start the paper trading runner (which runs both the **15m Adaptive Paper Trader** and the **24h Daily Paper Trader**):

```bash
cargo run -p tr-strategy --bin paper_bot
```

Once running:
- Open the live web dashboard at: **`http://127.0.0.1:8787`**
- Use the **Start / Stop Bot** button on the dashboard to control execution.
- Staged research refreshes at most once per rolling **24 hours** after the previous cycle completes; use the dashboard’s manual trigger for an immediate guarded run.

### Useful CLI Flags
- `--once` — Run a single tick and print the snapshot.
- `--port <PORT>` — Override the web dashboard port (default `8787`).
- `--tick-secs <SECS>` — Override the tick interval (default `60`).

---

## 4. Runtime Data Locations

Paper state, active strategy configs (`paper.json`), and staged research reports are stored in the platform data directory:
- **macOS**: `~/Library/Application Support/Bybit BTC Strategy Lab/`
- **Linux (Ubuntu / openSUSE)**: `~/.local/share/Bybit BTC Strategy Lab/` (or `$XDG_DATA_HOME/Bybit BTC Strategy Lab/`)
  - Primary 15m trader state & `strategies/US-BTCUSDT/paper.json` live at the root of this directory.
  - Secondary 24h trader state lives under `paper_24h/` inside this directory.

---

## 5. Troubleshooting

### OpenSSL / `pkg-config` errors on Linux
If `cargo check` or `cargo build` fails looking for `openssl` or `pkg-config`:
- **Ubuntu**:
  ```bash
  sudo apt-get update && sudo apt-get install -y pkg-config libssl-dev
  ```
- **openSUSE**:
  ```bash
  sudo zypper install -y pkg-config libopenssl-devel
  ```

### Port `8787` already in use
If `paper_bot` fails to bind `127.0.0.1:8787`, either stop the existing process or pass `--port <PORT>`:
```bash
cargo run -p tr-strategy --bin paper_bot -- --port 8788
```

### Verify the HTTP API with `curl`
Once `paper_bot` is running, verify that the dashboard API is responding:
```bash
curl -s http://127.0.0.1:8787/api/status
```
