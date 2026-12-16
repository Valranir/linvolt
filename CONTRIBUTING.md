# Contributing to `linvolt`

Thank you for helping improve `linvolt`. Because `linvolt` controls CPU voltage, power limits, and thermal registers, contributions follow strict safety, isolation, and verification practices.

---

## Development Environment (`devenv`)

This repository uses an isolated Nix/devenv toolchain defined in [`devenv.nix`](devenv.nix).

- **Do not** install global system/user packages (`cargo install`, `nix-env`, `pip install`, etc.) as part of development setup.
- Run all Cargo and Rust commands inside `devenv shell`:

```bash
devenv shell -- cargo build --workspace
devenv shell -- cargo run -p linvolt-cli -- --mock status
devenv shell -- cargo run -p linvolt-gui -- --mock
```

If you are developing on a standard Linux distribution without Nix, ensure `rustc`, `cargo`, `clippy`, `rustfmt`, `pkg-config`, GTK4 (`>= 4.14`), and Libadwaita (`>= 1.5`) development headers are installed.

---

## Testing & Hardware Safety Policy

1. **Zero real hardware access in tests:**
   - 100% of unit and integration tests must run against `MockBackend` (e.g., `MockBackend::new_i5_13450hx`, `MockBackend::new_uniform_8t`) and `MockAuthorizer`.
   - `cargo test` must **never** open `/dev/cpu/*/msr` or write `/sys/class/powercap/*`.
2. **Strict No-Overvolt Policy:**
   - FIVR voltage offsets must enforce `[-250.0, 0.0]` mV and reject non-finite or positive values.
3. **Read-Modify-Write (RMW) Preservation:**
   - Every non-mailbox MSR write (`0x610`, `0x1FC`, `0x1A2`, `0x64F`, `0x1B1`, `0x19C`) must read the current 64-bit register first and modify only documented target bitfields.
4. **Opt-In Lock Bits:**
   - Hardware lock bits (e.g., `MSR 0x610` bit 63) must never be set automatically.
5. **Privilege Separation & No External Wrappers:**
   - `linvolt-gui` must remain unprivileged (`euid == 0` refused).
   - Never shell out to external tuning binaries (`intel-undervolt`, `undervolt`, `throttled`, etc.).

---

## Required Checks Before Opening a Pull Request

All of the following checks must pass cleanly before submitting changes:

```bash
devenv shell -- cargo fmt --all -- --check
devenv shell -- cargo clippy --workspace --all-targets -- -D warnings
devenv shell -- env DISPLAY="" WAYLAND_DISPLAY="" cargo test --workspace
```

When modifying files in `data/` (`*.policy`, `*.conf`, `*.svg`), also validate XML syntax:

```bash
devenv shell -- python3 -c "import xml.etree.ElementTree as ET, glob; [ET.parse(p) for p in glob.glob('data/*.policy') + glob.glob('data/*.conf') + glob.glob('data/*.svg')]"
```

---

## Commit Message Convention

Use **Conventional Commits**:

- `feat:` new feature or capability
- `fix:` bug fix or safety correction
- `docs:` documentation updates
- `refactor:` code restructuring without behavior change
- `test:` adding or improving tests
- `chore:` build, CI, or maintenance tasks

Optional crate/component scopes (e.g., `feat(gui): ...`, `fix(cli): ...`) are encouraged.
