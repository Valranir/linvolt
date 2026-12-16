# `linvolt`

**Hardware-safe Intel CPU voltage (FIVR), power limit (TPL/RAPL/MMIO), throttling, Speed Shift HWP, and telemetry suite for Linux — written in Rust with a native GTK4 + Libadwaita GUI.**

`linvolt` provides direct, auditable control over Intel MSRs and Linux `powercap`/`cpufreq` interfaces without shelling out to external wrapper scripts, backed by a Polkit-gated system daemon, crash-safe boot guard, and an unprivileged desktop UI.

---

## Workspace Architecture

`linvolt` is organized as a 4-crate Cargo workspace under [`crates/`](crates/):

| Crate | Role |
|---|---|
| `linvolt-core` | Pure Rust hardware logic, `HardwareBackend` trait, `MockBackend` & `LinuxBackend`, MSR/RAPL/HWP bit-packing, safety guardrails, TOML config schema, telemetry, and TS-Bench engine. |
| `linvoltd` | Privileged systemd daemon exposing `org.linvolt.Daemon1` (`/org/linvolt/Daemon1`) over system D-Bus, gated by Polkit, with UPower AC/battery switching, `systemd-logind` resume restoration, crash-safe boot guard, and baseline capture. |
| `linvolt-cli` | CLI client (`status`, `apply`, `profile`, `safe-mode`, `confirm`, `save`, `revert`, `bench`) supporting D-Bus daemon mode, `--mock`, root-only `--direct`, `--read-only`, `--dry-run`, and `--json`. |
| `linvolt-gui` | Unprivileged GTK4 + Libadwaita desktop client (`org.linvolt.Linvolt`) communicating with `linvoltd` over D-Bus, with `--mock` mode for hardware-free UI preview. |

---

## Key Features

- **FIVR Voltage Offsets (`MSR 0x150`):** Per-plane undervolting across **Core**, **GPU**, **Cache**, **Uncore**, and **Analog I/O** via the Intel OC Mailbox, with immediate readback verification and BIOS lock detection.
- **Turbo Power Limits (`MSR 0x606` / `0x610` + `intel-rapl-mmio`):** Configure **PL1** and **PL2** power limits (`5.0–300.0 W`), `tau` time windows, enable/clamp flags, optional MMIO constraint synchronization, and periodic enforcement (`enforce_interval_secs`, default `5s`).
- **Thermal & Throttling Control:** Toggle **BD PROCHOT** (`MSR 0x1FC` bit 0), configure **PROCHOT offset** (`MSR 0x1A2` bits `29:24`, `0–63 °C` below TjMax), and manage **Turbo Boost** (`intel_pstate/no_turbo` / `MSR 0x1A0`).
- **Speed Shift (HWP) & Hybrid P/E-Core Bounds:** Automatic detection of hybrid P-core / E-core vs. uniform topologies via `cpufreq/policy*`, EPP (`energy_performance_preference`) selection, and per-domain / global frequency bounds (`min_mhz` / `max_mhz`).
- **Live Telemetry & Limit Reasons:** Real-time RAPL package power (`energy_uj`), `hwmon` package/core temperatures, active and latched **Limit Reasons** (`MSR 0x64F`, `0x19C`, `0x1B1` — Thermal, PROCHOT, PL1, PL2, EDP/Other, VR Thermal) with one-click latch clearing, and a rolling Cairo telemetry chart in the GUI.
- **Built-in TS-Bench Integrity Test:** Deterministic multi-threaded dual-pass checksum CPU stability benchmark (`quick`, `standard`, `extended` presets) built into both `linvolt-cli` and `linvolt-gui`.
- **AC/Battery & Suspend/Resume Automation:** UPower-driven automatic switching between `ac_profile` and `battery_profile`, plus `systemd-logind` `PrepareForSleep` profile re-application on resume from suspend.

---

## Hardware Safety Architecture

1. **Strict No-Overvolt Policy:** FIVR offset encoding rejects non-finite values and any offset outside `[-250.0, 0.0]` mV. Positive voltage offsets are never accepted.
2. **Read-Modify-Write (RMW) Preservation:** Every non-mailbox MSR write (`0x610`, `0x1FC`, `0x1A2`, `0x64F`, `0x1B1`, `0x19C`) reads the current 64-bit register first, modifies only the documented target bitfields, and preserves all unrelated/reserved bits.
3. **Opt-In Lock Bits:** Hardware lock bits (such as `MSR 0x610` bit 63) are never set automatically (`allow_lock = false` by default; requires explicit opt-in).
4. **Safe Mode Crash Guard:** Before applying a boot-time profile, `linvoltd` writes and `fsync`s `/var/lib/linvolt/pending_apply`. If a crash or hard reset leaves that marker behind on the next boot, `linvoltd` enters **Safe Mode** with zero hardware writes until cleared (`linvolt-cli safe-mode clear`).
5. **15-Second Confirm Watchdog:** Transient custom profile applies start a rollback timer (`confirm_timeout_secs`, default `15s`) and automatically revert to the prior state unless confirmed (`linvolt-cli confirm` or the GUI confirmation banner).
6. **Unprivileged GUI & Polkit Separation:** `linvolt-gui` checks `/proc/self/status` and refuses to run as root (`euid == 0`). Privileged operations stay inside `linvoltd` (hardened via systemd sandboxing) and require Polkit authorization (`org.linvolt.apply` / `org.linvolt.configure`).
7. **Direct-Mode Daemon Guard:** `linvolt-cli --direct` refuses hardware writes if `linvoltd` is already active on system D-Bus.

---

## Intel CPU Compatibility

- **Supported Generations:** Designed for **4th Gen (Haswell) through 14th Gen+ Intel Core** CPUs on Linux with the `msr` kernel module loaded and `intel_pstate` / `intel-rapl` available.
- **BIOS / Plundervolt & Core Ultra Note:** Many laptops and OEM desktops ship with **Undervolt Protection**, **Plundervolt mitigations**, or **CFG/OC Lock** enabled in BIOS/UEFI firmware, which blocks or silently ignores `MSR 0x150` voltage offset writes. Likewise, **Intel Core Ultra** (Meteor Lake, Arrow Lake, Lunar Lake) and locked mobile SKUs generally restrict FIVR `MSR 0x150` undervolting in firmware. On locked platforms, `linvolt` reports `bios_locked` cleanly while TPL power limits, HWP EPP/frequency bounds, thermal/PROCHOT controls, and telemetry continue to function where exposed by the kernel and CPU.

---

## Building & Installing

### 1. Standard Linux Distributions (without Nix)

#### Install Build Dependencies

- **Ubuntu 24.04+ / Debian:**
  ```bash
  sudo apt update
  sudo apt install -y build-essential pkg-config libgtk-4-dev libadwaita-1-dev
  ```
  *(Ensure Rust `rustc`/`cargo` toolchain is installed via `rustup` or distribution packages.)*

- **Fedora:**
  ```bash
  sudo dnf install -y gcc pkgconf-pkg-config gtk4-devel libadwaita-devel rust cargo
  ```

- **Arch Linux:**
  ```bash
  sudo pacman -S --needed base-devel pkgconf gtk4 libadwaita rust
  ```

#### Build & Install Binaries and System Assets

```bash
cargo build --release --workspace

# Install binaries (data/linvoltd.service expects /usr/bin/linvoltd)
sudo install -Dm755 target/release/linvoltd /usr/bin/linvoltd
sudo install -Dm755 target/release/linvolt-cli /usr/bin/linvolt-cli
sudo install -Dm755 target/release/linvolt-gui /usr/bin/linvolt-gui

# Install systemd, D-Bus, Polkit, desktop entry, and icon assets
sudo install -Dm644 data/linvoltd.service /etc/systemd/system/linvoltd.service
sudo install -Dm644 data/org.linvolt.Daemon1.conf /etc/dbus-1/system.d/org.linvolt.Daemon1.conf
sudo install -Dm644 data/org.linvolt.policy /usr/share/polkit-1/actions/org.linvolt.policy
sudo install -Dm644 data/org.linvolt.Linvolt.desktop /usr/share/applications/org.linvolt.Linvolt.desktop
sudo install -Dm644 data/org.linvolt.Linvolt.svg /usr/share/icons/hicolor/scalable/apps/org.linvolt.Linvolt.svg

# Load the msr kernel module and enable linvoltd
sudo modprobe msr
echo "msr" | sudo tee /etc/modules-load.d/linvolt-msr.conf
sudo systemctl daemon-reload
sudo systemctl enable --now linvoltd
```

---

### 2. Isolated `devenv` & NixOS

#### Development & Preview with `devenv`

All toolchains and GTK4/Libadwaita dependencies are declared in [`devenv.nix`](devenv.nix):

```bash
# Build all 4 crates inside the isolated environment
devenv shell -- cargo build --release --workspace

# Preview the GUI without root or real hardware access
devenv shell -- cargo run -p linvolt-gui -- --mock
```

#### NixOS Module (`nix/nixos-module.nix`)

Import [`nix/nixos-module.nix`](nix/nixos-module.nix) in your NixOS configuration and enable `services.linvolt`:

```nix
{ pkgs, ... }:
{
  imports = [ ./nix/nixos-module.nix ];

  services.linvolt = {
    enable = true;
    # package = ...; # Set to your built linvolt package
    loadMsrModule = true;
    enforceIntervalSecs = 5;
    confirmTimeoutSecs = 15;
    acProfile = "Balanced";
    batteryProfile = "Battery";
  };
}
```

The module automatically loads the `msr` kernel module, enables Polkit and UPower, installs the D-Bus policy and desktop files, and configures the hardened `linvoltd` systemd service.

---

## Safe Verification Workflow

Always validate behavior in mock or read-only modes before applying live changes:

```bash
# 1. Pure in-memory mock testing (zero hardware access, no root needed)
linvolt-cli --mock status
linvolt-cli --mock apply --profile Balanced
linvolt-cli --mock bench --preset quick
linvolt-gui --mock

# 2. Read-only and dry-run hardware inspection (no MSR/sysfs writes)
sudo linvolt-cli --direct --read-only status
sudo linvolt-cli --direct --dry-run apply --profile Balanced

# 3. Daemon D-Bus status & Safe Mode checks (unprivileged client -> linvoltd)
linvolt-cli status
linvolt-cli profile list
linvolt-cli safe-mode status
```

---

## License

`linvolt` is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [`LICENSE`](LICENSE) for the full license text.
