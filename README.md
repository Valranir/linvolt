# linvolt

**Lower Intel CPU temperatures, undervolt safely, and manage power limits on Linux with a native desktop app.**

Built in Rust with GTK4 & Libadwaita. No root GUI, no wrapper scripts — changes go through a safe background service with a 15-second auto-revert timer and crash recovery.

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat&logo=gnu&logoColor=white" alt="License: GPL-3.0-or-later" /></a>
  <img src="https://img.shields.io/badge/Rust-100%25-dea584?style=flat&logo=rust&logoColor=white" alt="100% Rust" />
  <img src="https://img.shields.io/badge/GUI-GTK4%20%2B%20Libadwaita-4a86cf?style=flat&logo=gtk&logoColor=white" alt="GTK4 + Libadwaita" />
  <img src="https://img.shields.io/badge/Platform-Linux%20x86__64-fcc624?style=flat&logo=linux&logoColor=black" alt="Linux x86_64" />
  <img src="https://img.shields.io/badge/NixOS-Module%20Included-5277c3?style=flat&logo=nixos&logoColor=white" alt="NixOS Module Included" />
</p>

<p align="center">
  <img src="docs/assets/dashboard.png" alt="linvolt Dashboard showing live telemetry, power/thermal/frequency charts, per-core temperatures, and Limit Reasons on Intel Core i5-13450HX" width="900" />
</p>

<details>
<summary>More Screenshots (Voltage, Power Limits, Throttling, Benchmark, Profiles)</summary>

| Voltage (FIVR) | Power Limits (TPL) |
|---|---|
| ![FIVR Voltage Offsets](docs/assets/fivr.png) | ![Power Limits TPL](docs/assets/tpl.png) |

| Throttling &amp; Speed Shift | Built-in Benchmark |
|---|---|
| ![Throttling and HWP](docs/assets/throttling.png) | ![TS-Bench Benchmark](docs/assets/benchmark.png) |

| Profiles &amp; Safety |
|---|
| ![Profiles and Safety](docs/assets/profiles.png) |

</details>

---

## Features

- **Undervolting:** Lower voltage offsets across Core, GPU, Cache, Uncore, and Analog I/O with live readback verification and automatic BIOS lock detection.
- **Power Limits (PL1 / PL2):** Cap sustained and short-burst wattage, toggle power clamping, optionally sync OEM limits, and keep limits from being silently reset.
- **Temperature & Speed Control:** Toggle BD PROCHOT, adjust your temperature target below TjMax, turn Turbo Boost on or off, and tune Speed Shift & P/E-core frequency limits.
- **Live Monitoring:** Real-time charts for package power, package temperature, per-core temperatures, core clocks, and throttling reasons with one-click latch clearing.
- **Built-in Stability Benchmark (TS-Bench):** Run quick, standard, or extended stress tests and watch live power, temperature, and frequency graphs in a dedicated monitor window while tracking your best time.
- **Automatic Profiles:** Switch automatically between AC and battery profiles, restore your settings after sleep/resume, or import existing settings directly from a Windows `ThrottleStop.ini` file.

## Built-in Safety

- **No Overvolting:** Positive voltage offsets are blocked (`-250 mV` to `0 mV` only).
- **15-Second Undo Timer:** Every new change asks you to confirm within 15 seconds — if the system freezes, settings roll back automatically.
- **Crash-Safe Recovery:** If a boot-time profile ever causes a hard crash, `linvolt` starts in **Safe Mode** and leaves hardware untouched until you clear it.
- **No Root GUI:** The desktop app runs as your normal user and requests password authorization via Polkit only when applying changes.
- **Factory Defaults Preserved:** Hardware lock bits stay off unless you explicitly opt in, and switching back to `Default` restores your laptop's original limits and PROCHOT offset.

---

## Hardware Compatibility Matrix

Only hardware tested on real machines is marked `Supported`. Firmware behavior (BIOS undervolt locks, OEM power caps) varies by laptop and motherboard.

| CPU Family | Verified Model(s) | FIVR Undervolt | PL1/PL2 &amp; MMIO | HWP &amp; Thermal | Suspend / Resume | Overall |
|---|---|---|---|---|---|---|
| **8th / 9th Gen (Coffee Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **10th Gen (Comet Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **11th Gen (Tiger / Rocket Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **12th Gen (Alder Lake H/HX/K)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **13th / 14th Gen (Raptor Lake H/HX/K)** | `i5-13450HX` | `Supported` | `Supported` | `Supported` | `Untested` | `Supported` |
| **Core Ultra (Meteor Lake / Arrow Lake)** | — | `Blocked by Firmware` | `Untested` | `Untested` | `Untested` | `Untested` |

- **`Supported`**: Verified working on real hardware.
- **`Partially Supported`**: Works with known firmware/OEM caveats.
- **`Blocked by Firmware`**: BIOS locks undervolting; power limits, speed controls, and monitoring still work where exposed.
- **`Untested`**: Not yet verified on physical hardware.
- *4th–7th Gen (Haswell–Kaby Lake) share the same interface, but are not actively tracked above.*

Have another Intel machine? Submit a [Hardware Compatibility Report](https://github.com/Valranir/linvolt/issues/new?template=hardware-report.yml).

---

## Building & Installing

### 1. Arch Linux & CachyOS (Recommended Source Build)

`linvolt` runs natively on **Arch Linux**, **CachyOS**, **EndeavourOS**, and other Arch derivatives (`systemd`, `dbus`, `upower`, `polkit`, GTK >= 4.14, libadwaita >= 1.5, and the `msr` kernel module are all available out of the box).

#### Install Dependencies & Runtime Services

```bash
sudo pacman -S --needed base-devel pkgconf git gtk4 libadwaita rust upower polkit
```

*(Note: If you use `rustup` instead of Arch's `rust` package, make sure `rustup default stable` is set.)*

#### Build as Normal User & Install System-Wide

```bash
git clone https://github.com/Valranir/linvolt.git
cd linvolt
make build
sudo make install
```

> **Note:** Always run `make build` as your normal user and only `sudo make install` as root so `cargo`/`rustc` runs with your normal toolchain and `target/` stays user-owned.

`sudo make install` installs `linvoltd`, `linvolt-cli`, and `linvolt-gui` under `/usr/bin`, installs the systemd unit, D-Bus policy, Polkit actions, desktop entry, and icon, loads the `msr` module persistently (`/etc/modules-load.d/linvolt-msr.conf`), reloads D-Bus, and enables `linvoltd`.

#### Verify the Installation

```bash
systemctl status linvoltd
linvolt-cli status
linvolt-gui
```

- **KDE Plasma / GNOME:** Ships a built-in Polkit dialog; GUI `Apply` / `Save` prompts for your password automatically.
- **Hyprland / Niri / Sway:** Minimal Wayland compositors require a Polkit authentication agent in your session (see [Polkit Authentication Agent](#polkit-authentication-agent-wayland--minimal-wms) below).

To uninstall cleanly:

```bash
sudo make uninstall
```

---

### 2. Quick Install from GitHub Releases (x86_64)

Pre-built release archives (`linvolt-<tag>-x86_64-linux.tar.gz` + `SHA256SUMS`) are published on the [GitHub Releases](https://github.com/Valranir/linvolt/releases) page:

```bash
# 1. Download both the tarball and SHA256SUMS, then verify integrity
sha256sum -c SHA256SUMS --ignore-missing

# 2. Extract and install system-wide (no Rust compiler needed)
tar -xzf linvolt-*-x86_64-linux.tar.gz
cd linvolt-*-x86_64-linux
sudo make install
```

*(Release binaries are built on Ubuntu 24.04 x86_64 against GTK >= 4.14 and libadwaita >= 1.5, and run on modern Arch, CachyOS, Fedora, and Ubuntu 24.04+ systems. If your distribution ships older shared libraries, build from source instead.)*

---

### 3. Fedora, Ubuntu 24.04+ & Debian 13+

- **Fedora Workstation:**
  ```bash
  sudo dnf install -y gcc pkgconf-pkg-config gtk4-devel libadwaita-devel rust cargo upower polkit
  ```
- **Ubuntu 24.04+ / Debian 13+ (Trixie):**
  ```bash
  sudo apt update
  sudo apt install -y build-essential pkg-config libgtk-4-dev libadwaita-1-dev upower policykit-1
  ```
  *(Ensure Rust `rustc`/`cargo` is installed via [rustup.rs](https://rustup.rs). Note: Ubuntu 22.04 and Debian 12 ship GTK < 4.14, which is too old for `linvolt-gui`; `linvoltd` and `linvolt-cli` can still be built individually with `cargo build --release -p linvoltd -p linvolt-cli`.)*

Then build and install as normal user + `sudo`:

```bash
make build
sudo make install
```

*(Distro packagers can pass `DESTDIR=/path/to/pkgroot PREFIX=/usr` to `make install`.)*

---

### 4. Bazzite & Immutable Distros (Fedora Atomic / Silverblue)

On immutable distributions such as **Bazzite** or **Fedora Silverblue/Kinoite**, `/usr` is mounted read-only (`ostree`), so standard `sudo make install` into `/usr` does not apply directly yet.

- Native RPM / COPR (`rpm-ostree`) packaging is planned after multi-generation hardware verification.
- In the meantime, you can safely run **read-only diagnostics** directly from an extracted [GitHub Release](https://github.com/Valranir/linvolt/releases) tarball without modifying the system:
  ```bash
  sudo ./bin/linvolt-cli --direct --read-only status
  ```

---

### 5. Important Notes (Secure Boot & Polkit Agents)

#### Secure Boot & Kernel Lockdown

When **UEFI Secure Boot** is enabled (common on dual-boot Windows/Linux gaming setups), the Linux kernel activates **Kernel Lockdown** (`integrity` mode), which blocks writes to `/dev/cpu/*/msr` even as `root`.
- `linvolt` detects this safely (`MSR access unavailable: kernel lockdown`) without crashing.
- Sysfs-based telemetry, HWP EPP/frequency bounds, and `intel-rapl-mmio` power limits still work where exposed, while **FIVR undervolting (`MSR 0x150`) and MSR TPL control require disabling Secure Boot in UEFI**.

#### Polkit Authentication Agent (Wayland / Minimal WMs)

Because `linvolt-gui` runs unprivileged and authorizes changes through Polkit, minimal compositors and window managers without a built-in authentication dialog (such as **Hyprland**, **Niri**, or **Sway**) must have a Polkit authentication agent running in the session:
- **Arch / CachyOS / Fedora / Ubuntu:** Install and autostart `soteria`, `polkit-gnome`, or `lxqt-policykit` with your WM session.
- **NixOS:** Add `security.soteria.enable = true;` alongside `security.polkit.enable = true;`.

---

### 6. NixOS & Isolated `devenv`

<details>
<summary>NixOS Flake Module (`flake.nix` / `nix/nixos-module.nix`) and `devenv` Preview</summary>

Add `linvolt` to your NixOS system flake inputs and enable `services.linvolt`:

```nix
# flake.nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    linvolt.url = "github:Valranir/linvolt";
  };

  outputs = { nixpkgs, linvolt, ... }: {
    nixosConfigurations.<host> = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        linvolt.nixosModules.default
        {
          services.linvolt = {
            enable = true;
            mutableConfig = true; # Allow GUI/CLI `save` to persist `/etc/linvolt/config.toml`
            loadMsrModule = true;
            enforceIntervalSecs = 5;
            confirmTimeoutSecs = 15;
            acProfile = "Balanced";
            batteryProfile = "Battery";
          };
        }
      ];
    };
  };
}
```

If you prefer not to use flakes, import [`nix/nixos-module.nix`](nix/nixos-module.nix) directly and set `services.linvolt.package`. For isolated local development and hardware-free `--mock` GUI preview, [`devenv.nix`](devenv.nix) provides the full Rust + GTK4/Libadwaita environment:

```bash
devenv shell -- cargo build --release --workspace
devenv shell -- cargo run -p linvolt-gui -- --mock
```

</details>

---

## CLI Reference (`linvolt-cli`)

By default, `linvolt-cli` communicates with the `linvoltd` system daemon over D-Bus (prompting via Polkit when needed, with no `sudo` required). Run `linvolt-cli --help` or `linvolt-cli <command> --help` (for example `linvolt-cli set --help`) to inspect all flags.

| Command | Description |
|---|---|
| `linvolt-cli status` | Read live FIVR offsets, PL1/PL2 (MSR & MMIO), thermals, HWP/EPP, and Limit Reasons |
| `linvolt-cli set [FLAGS]` | Adjust individual voltage, power limit, thermal, or EPP values directly |
| `linvolt-cli apply --profile <NAME>` | Apply a profile (`--config <PATH>` for a custom TOML file; `--no-confirm` to skip watchdog) |
| `linvolt-cli profile list` | List available profiles and show the active profile |
| `linvolt-cli profile set <NAME>` | Switch the active daemon profile |
| `linvolt-cli confirm` | Confirm a pending transient `set` / `apply` before the 15s rollback timer expires |
| `linvolt-cli save` | Persist the currently applied profile settings to `/etc/linvolt/config.toml` |
| `linvolt-cli revert` | Roll back unsaved transient settings to the last saved profile |
| `linvolt-cli safe-mode status \| clear` | Inspect or exit crash-guard Safe Mode without touching hardware |
| `linvolt-cli bench [--threads N] [--preset quick\|standard\|extended]` | Run the deterministic fixed-workload CPU stability test (TS Bench) |
| `linvolt-cli import-throttlestop <PATH> [--profile NAME] [--apply]` | Preview or apply settings imported safely from a Windows `ThrottleStop.ini` file |

### Common CLI Examples

```bash
# Inspect live CPU telemetry, limits, and active profile
linvolt-cli status

# Change PL1 to 65 W with clamping and MMIO sync, then confirm & save
linvolt-cli set --pl1 65 --pl1-clamp true --sync-mmio true
linvolt-cli confirm
linvolt-cli save

# Apply Core and Cache undervolts, test stability, then confirm or revert
linvolt-cli set --core -50 --cache -40
linvolt-cli bench --preset quick
linvolt-cli confirm    # or: linvolt-cli revert

# Adjust Speed Shift EPP and PROCHOT offset (e.g. 5 C below TjMax)
linvolt-cli set --epp performance --prochot-offset 5

# Switch between built-in profiles
linvolt-cli profile list
linvolt-cli profile set Performance
```

*(Add `--json` to any command for machine-readable output.)*

---

<details>
<summary>Technical Architecture &amp; Developer Diagnostics</summary>

### Workspace Architecture

`linvolt` is organized as a 4-crate Cargo workspace under [`crates/`](crates/):

| Crate | Role |
|---|---|
| `linvolt-core` | Pure Rust hardware logic, `HardwareBackend` trait, `MockBackend` & `LinuxBackend`, MSR/RAPL/HWP bit-packing, safety guardrails, TOML config schema, telemetry, and TS-Bench engine. |
| `linvoltd` | Privileged systemd daemon exposing `org.linvolt.Daemon1` (`/org/linvolt/Daemon1`) over system D-Bus, gated by Polkit, with UPower AC/battery switching, `systemd-logind` resume restoration, crash-safe boot guard, and baseline capture. |
| `linvolt-cli` | CLI client supporting D-Bus daemon mode, `--mock`, root-only `--direct`, `--read-only`, `--dry-run`, and `--json`. |
| `linvolt-gui` | Unprivileged GTK4 + Libadwaita desktop client (`org.linvolt.Linvolt`) communicating with `linvoltd` over D-Bus, with `--mock` mode for hardware-free UI preview. |

### Registers &amp; Safety Details

- **FIVR Voltage Offsets:** `MSR 0x150` (Intel OC Mailbox) with readback verification and strict `[-250.0, 0.0]` mV clamping.
- **Power Limits &amp; Sync:** `MSR 0x606` / `0x610` + `intel-rapl-mmio` sysfs with Read-Modify-Write preservation, opt-in lock bit 63 (`allow_lock = false` by default), and periodic drift enforcement (`enforce_interval_secs`, default `5s`).
- **Thermal &amp; Limit Reasons:** `MSR 0x1FC` (BD PROCHOT), `MSR 0x1A2` (PROCHOT offset), `intel_pstate/no_turbo` (`MSR 0x1A0`), and `MSR 0x64F` / `0x19C` / `0x1B1`.
- **Crash-Safe Recovery:** Boot-time profile applies write and `fsync` `/var/lib/linvolt/pending_apply`; a stale marker on next boot forces Safe Mode with zero hardware writes until cleared (`linvolt-cli safe-mode clear`).
- **Direct-Mode Guard:** `linvolt-cli --direct` refuses hardware writes if `linvoltd` is already active on system D-Bus.

### Safe Diagnostics &amp; Dry-Run Verification

```bash
# Inspect real hardware safely without modifying any MSRs or sysfs
sudo linvolt-cli --direct --read-only status

# Preview exact 64-bit MSR hex changes before writing anything
sudo linvolt-cli --direct --dry-run set --pl1 65 --core -50
sudo linvolt-cli --direct --dry-run apply --profile Balanced

# Unprivileged developer preview without hardware access
linvolt-gui --mock
```

</details>

---

## License

`linvolt` is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [`LICENSE`](LICENSE) for the full license text.
