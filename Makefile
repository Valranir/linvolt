PREFIX ?= /usr
DESTDIR ?=
BIN_DIR ?= $(if $(wildcard target/release/linvoltd),target/release,bin)

BINDIR := $(DESTDIR)$(PREFIX)/bin
SYSTEMD_DIR := $(DESTDIR)/etc/systemd/system
DBUS_DIR := $(DESTDIR)/etc/dbus-1/system.d
POLKIT_DIR := $(DESTDIR)$(PREFIX)/share/polkit-1/actions
APPS_DIR := $(DESTDIR)$(PREFIX)/share/applications
ICONS_DIR := $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps
MODULES_LOAD_DIR := $(DESTDIR)/etc/modules-load.d

.PHONY: build install uninstall test

build:
	cargo build --release --workspace

test:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
	DISPLAY="" WAYLAND_DISPLAY="" cargo test --workspace

install:
	@for b in linvoltd linvolt-cli linvolt-gui; do \
		if [ ! -x "$(BIN_DIR)/$$b" ]; then \
			echo "Error: '$(BIN_DIR)/$$b' not found. Run 'make build' as your normal user first (or unpack a release tarball)." >&2; \
			exit 1; \
		fi; \
	done
	install -Dm755 "$(BIN_DIR)/linvoltd" "$(BINDIR)/linvoltd"
	install -Dm755 "$(BIN_DIR)/linvolt-cli" "$(BINDIR)/linvolt-cli"
	install -Dm755 "$(BIN_DIR)/linvolt-gui" "$(BINDIR)/linvolt-gui"
	install -d "$(SYSTEMD_DIR)"
	sed "s|ExecStart=/usr/bin/linvoltd|ExecStart=$(PREFIX)/bin/linvoltd|" data/linvoltd.service > "$(SYSTEMD_DIR)/linvoltd.service"
	chmod 644 "$(SYSTEMD_DIR)/linvoltd.service"
	install -Dm644 data/org.linvolt.Daemon1.conf "$(DBUS_DIR)/org.linvolt.Daemon1.conf"
	install -Dm644 data/org.linvolt.policy "$(POLKIT_DIR)/org.linvolt.policy"
	install -Dm644 data/org.linvolt.Linvolt.desktop "$(APPS_DIR)/org.linvolt.Linvolt.desktop"
	install -Dm644 data/org.linvolt.Linvolt.svg "$(ICONS_DIR)/org.linvolt.Linvolt.svg"
	install -d "$(MODULES_LOAD_DIR)"
	printf "msr\n" > "$(MODULES_LOAD_DIR)/linvolt-msr.conf"
	@if [ -z "$(DESTDIR)" ]; then \
		modprobe msr || true; \
		systemctl reload dbus 2>/dev/null || true; \
		systemctl daemon-reload; \
		systemctl enable --now linvoltd; \
		gtk-update-icon-cache -q -t -f "$(PREFIX)/share/icons/hicolor" 2>/dev/null || true; \
		update-desktop-database -q "$(PREFIX)/share/applications" 2>/dev/null || true; \
	fi

uninstall:
	@if [ -z "$(DESTDIR)" ]; then \
		systemctl disable --now linvoltd || true; \
	fi
	rm -f "$(BINDIR)/linvoltd" "$(BINDIR)/linvolt-cli" "$(BINDIR)/linvolt-gui"
	rm -f "$(SYSTEMD_DIR)/linvoltd.service"
	rm -f "$(DBUS_DIR)/org.linvolt.Daemon1.conf"
	rm -f "$(POLKIT_DIR)/org.linvolt.policy"
	rm -f "$(APPS_DIR)/org.linvolt.Linvolt.desktop"
	rm -f "$(ICONS_DIR)/org.linvolt.Linvolt.svg"
	rm -f "$(MODULES_LOAD_DIR)/linvolt-msr.conf"
	@if [ -z "$(DESTDIR)" ]; then \
		systemctl reload dbus 2>/dev/null || true; \
		systemctl daemon-reload || true; \
	fi
