# Security Policy

`linvolt` interacts with low-level Intel CPU Model-Specific Registers (`/dev/cpu/*/msr`) and Linux `powercap`/`cpufreq` sysfs interfaces. Security and hardware safety are treated as primary design invariants.

---

## Privilege Separation Model

`linvolt` enforces strict separation between unprivileged user interfaces and privileged hardware access:

1. **Unprivileged GUI (`linvolt-gui`):**
   - Explicitly checks its effective UID (`/proc/self/status`) before initializing GTK4/Libadwaita and **refuses to run as root (`euid == 0`)**.
   - Communicates exclusively with `linvoltd` over D-Bus (`org.linvolt.Daemon1`) or runs in-memory with `--mock`.
2. **Privileged System Daemon (`linvoltd`):**
   - Owns `org.linvolt.Daemon1` at `/org/linvolt/Daemon1` on the system bus (configured in `data/org.linvolt.Daemon1.conf`).
   - All mutating D-Bus methods are gated by **Polkit** (`org.freedesktop.PolicyKit1`) via `data/org.linvolt.policy`:
     - `org.linvolt.apply` (`auth_admin_keep` active, `auth_admin` otherwise): applying transient profiles, switching active profiles, confirming, reverting, clearing latched limit-reason bits.
     - `org.linvolt.configure` (`auth_admin_keep` active, `auth_admin` otherwise): persisting profile changes to `/etc/linvolt/config.toml` and clearing crash-guard Safe Mode.
   - Read-only telemetry queries (`get_status_json`, `list_profiles`, `get_active_profile`, `get_safe_mode`) do not mutate hardware state.
   - Run under systemd hardening (`data/linvoltd.service`): `CapabilityBoundingSet=CAP_SYS_RAWIO CAP_DAC_OVERRIDE`, `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, `NoNewPrivileges=yes`, and narrowly scoped `ReadWritePaths`.
3. **Direct CLI Guard (`linvolt-cli --direct`):**
   - Intended only for explicit root-level administration or `--read-only`/`--dry-run` diagnostics.
   - Refuses `--direct` hardware writes whenever `linvoltd` is active on the system D-Bus to prevent split-brain register mutations.

---

## Hardware Safety Boundaries

All hardware mutations flow through `linvolt-core` and enforce non-bypassable bounds:

- **Strict No-Overvolt Policy:** FIVR mailbox encoding (`MSR 0x150`) rejects non-finite values and any offset outside `[-250.0, 0.0]` mV. Positive voltage offsets are never permitted.
- **Power & Thermal Bounds:** PL1/PL2 limits are bounded to `[5.0, 300.0]` W with finite positive `tau_secs`. PROCHOT offsets (`MSR 0x1A2`) are bounded to `[0, 63]` °C below TjMax.
- **Read-Modify-Write (RMW) Preservation:** Non-mailbox MSR updates (`0x610`, `0x1FC`, `0x1A2`, `0x64F`, `0x1B1`, `0x19C`) read the current 64-bit register first and preserve unrelated/reserved bits.
- **Opt-In Hardware Locks:** Lock bits (such as `MSR 0x610` bit 63) are never enabled automatically (`allow_lock = false` by default).
- **Crash-Safe Boot Guard:** Boot-time profile application writes and fsyncs `/var/lib/linvolt/pending_apply` beforehand; an unclean reboot leaves the marker intact and forces `linvoltd` into **Safe Mode** (zero hardware writes) until explicitly cleared.
- **Confirmation Watchdog:** Transient custom applies revert automatically after `confirm_timeout_secs` (default `15s`) unless confirmed.

---

## Supported Versions

Security and safety fixes are applied to the latest development branch and released versions on `main`.

---

## Reporting a Vulnerability

If you discover a privilege escalation path, Polkit/D-Bus authorization bypass, unsafe MSR/sysfs mutation, or hardware-safety invariant violation:

1. **Do not** open a public issue with exploit details for unpatched privilege-escalation or hardware-safety bypasses.
2. Report privately via **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab), or contact the repository maintainers directly if advisories are unavailable.
3. Include:
   - Affected crate(s), binary, or configuration file (`linvolt-core`, `linvoltd`, `linvolt-cli`, `linvolt-gui`, `data/`).
   - Steps to reproduce (prefer `--mock` / `--dry-run` traces where possible).
   - Expected vs. actual safety or authorization behavior.

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.
