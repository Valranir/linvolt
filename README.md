# ⚡ linvolt — Hardware-Safe Intel CPU Tuning Suite for Linux

**Direct, auditable Intel CPU voltage (FIVR), power limit (TPL/RAPL/MMIO), throttling, and telemetry control — built in Rust with a native GTK4 + Libadwaita desktop GUI.**

*No external wrapper scripts, no root GUI. Powered by a **Polkit-gated systemd daemon**, **crash-safe boot guard**, **15s confirm watchdog**, and a **deterministic TS-Bench stability engine**.*

**FIVR Undervolting • TPL & MMIO Clamp • BD PROCHOT & TjMax • Hybrid P/E-Core HWP • Live Limit Reasons • TS-Bench • 100% Rust**

---

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat&logo=gnu&logoColor=white" alt="License: GPL-3.0-or-later" /></a>
  <img src="https://img.shields.io/badge/Rust-100%25-dea584?style=flat&logo=rust&logoColor=white" alt="100% Rust" />
  <img src="https://img.shields.io/badge/GUI-GTK4%20%2B%20Libadwaita-4a86cf?style=flat&logo=gtk&logoColor=white" alt="GTK4 + Libadwaita" />
  <img src="https://img.shields.io/badge/Platform-Linux%20x86__64-fcc624?style=flat&logo=linux&logoColor=black" alt="Linux x86_64" />
  <img src="https://img.shields.io/badge/Privilege-D--Bus%20%2B%20Polkit-2ea44f?style=flat" alt="D-Bus + Polkit" />
  <img src="https://img.shields.io/badge/NixOS-Module%20Included-5277c3?style=flat&logo=nixos&logoColor=white" alt="NixOS Module Included" />
</p>

<p align="center">
  <img src="docs/assets/dashboard.png" alt="linvolt Dashboard showing live telemetry, power/thermal/frequency charts, per-core temperatures, and Limit Reasons on Intel Core i5-13450HX" width="900" />
</p>

<details>
<summary>More Screenshots (FIVR, Power Limits, Throttling &amp; HWP, TS-Bench, Profiles &amp; Safety)</summary>

| Voltage (FIVR) | Power (TPL &amp; MMIO) |
|---|---|
| ![FIVR Voltage Offsets](docs/assets/fivr.png) | ![Power Limits TPL](docs/assets/tpl.png) |

| Throttling &amp; HWP | TS-Bench Integrity Test |
|---|---|
| ![Throttling and HWP](docs/assets/throttling.png) | ![TS-Bench Benchmark](docs/assets/benchmark.png) |

| Profiles &amp; Safety |
|---|
| ![Profiles and Safety](docs/assets/profiles.png) |

</details>

---

## Workspace Architecture

`linvolt` is organized as a 4-crate Cargo workspace under [`crates/`](crates/):

| Crate | Role |
|---|---|
| `linvolt-core` | Pure Rust hardware logic, `HardwareBackend` trait, `MockBackend` & `LinuxBackend`, MSR/RAPL/HWP bit-packing, safety guardrails, TOML config schema, telemetry, and TS-Bench engine. |
| `linvoltd` | Privileged systemd daemon exposing `org.linvolt.Daemon1` (`/org/linvolt/Daemon1`) over system D-Bus, gated by Polkit, with UPower AC/battery switching, `systemd-logind` resume restoration, crash-safe boot guard, and baseline capture. |
| `linvolt-cli` | CLI client (`status`, `set`, `apply`, `profile`, `safe-mode`, `confirm`, `save`, `revert`, `bench`) supporting D-Bus daemon mode, `--mock`, root-only `--direct`, `--read-only`, `--dry-run`, and `--json`. |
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

## Hardware Compatibility Matrix

The table below reflects **only what has been verified on real hardware**. Each generation lists the architecture family along with the specific CPU model(s) tested so far, because firmware behavior (BIOS OC Lock, Undervolt Protection, EC/MMIO limits) varies by vendor and laptop/motherboard.

| CPU Family | Verified Model(s) | FIVR Undervolt | PL1/PL2 &amp; MMIO | HWP &amp; Thermal | Suspend / Resume | Overall |
|---|---|---|---|---|---|---|
| **8th / 9th Gen (Coffee Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **10th Gen (Comet Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **11th Gen (Tiger / Rocket Lake)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **12th Gen (Alder Lake H/HX/K)** | — | `Untested` | `Untested` | `Untested` | `Untested` | `Untested` |
| **13th / 14th Gen (Raptor Lake H/HX/K)** | `i5-13450HX` | `Supported` | `Supported` | `Supported` | `Untested` | `Supported` |
| **Core Ultra (Meteor Lake / Arrow Lake)** | — | `Blocked by Firmware` | `Untested` | `Untested` | `Untested` | `Untested` |

**Status Legend:**
- **`Supported`**: Verified working with live readback / hardware enforcement on at least one real machine.
- **`Partially Supported`**: Core tuning or telemetry works, with specific caveats (e.g., EC drift or partial domain lock).
- **`Blocked by Firmware`**: Firmware/BIOS (e.g., Undervolt Protection, Plundervolt mitigation, Core Ultra lock) prevents `MSR 0x150` undervolting; TPL, HWP, thermal controls, and telemetry still work where exposed.
- **`Untested`**: Not yet verified on physical hardware in that generation.

**Important Firmware &amp; Hardware Checks:**
- **BIOS OC Lock &amp; Undervolt Protection:** Many laptops ship with `Undervolt Protection` or `OC Lock` enabled in UEFI/BIOS, which causes `MSR 0x150` writes to fail readback or be ignored.
- **MSR vs. MMIO Conflicts:** OEM embedded controllers frequently lower `intel-rapl-mmio` independently of `MSR 0x610`; `linvoltd` tracks both and reconciles drift automatically when `sync_mmio = true`.
- **Suspend / Resume Persistence:** Intel CPU registers reset across `S3` / `s2idle` sleep; `linvoltd` listens to `systemd-logind`'s `PrepareForSleep` signal to reapply the active profile on wake.
- *Older CPUs:* 4th–7th Gen (Haswell through Kaby Lake) share the same MSR interface, but are not actively tracked in the matrix above.

Have an Intel system to test? Start with safe read-only diagnostics (`sudo linvolt-cli --direct --read-only status` or **Export Diagnostics JSON** in the GUI) and submit a [Hardware Compatibility Report](https://github.com/Valranir/linvolt/issues/new?template=hardware-report.yml).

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

*(Global flags `--json` produces machine-readable output. Advanced diagnostics flags `--direct --read-only` and `--direct --dry-run` inspect or preview exact MSR hex diffs as root without running `linvoltd`.)*

---

## Diagnostics & Safe Verification

For dry-run MSR hex inspection without `linvoltd` (or developer testing):

```bash
# Inspect real hardware safely without modifying any MSRs or sysfs
sudo linvolt-cli --direct --read-only status

# Preview exact 64-bit MSR hex changes before writing anything
sudo linvolt-cli --direct --dry-run set --pl1 65 --core -50
sudo linvolt-cli --direct --dry-run apply --profile Balanced

# Unprivileged developer preview without hardware access
linvolt-gui --mock
```

---

## License

`linvolt` is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [`LICENSE`](LICENSE) for the full license text.
