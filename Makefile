PREFIX ?= $(HOME)/.local
SYSTEMD_DIR ?= $(HOME)/.config/systemd/user
APPS_DIR ?= $(HOME)/.local/share/applications

build:
	cargo build --release

install: build
	install -Dm755 target/release/patchwire $(PREFIX)/bin/patchwire
	install -Dm755 target/release/patchwire-gtk $(PREFIX)/bin/patchwire-gtk
	install -Dm644 data/patchwire.service $(SYSTEMD_DIR)/patchwire.service

	sed -i "s|/usr/bin|$(PREFIX)/bin|" $(SYSTEMD_DIR)/patchwire.service
	install -Dm644 data/patchwire.desktop $(APPS_DIR)/patchwire.desktop
	sed -i "s|^Exec=patchwire-gtk|Exec=$(PREFIX)/bin/patchwire-gtk|" $(APPS_DIR)/patchwire.desktop
	install -Dm644 data/com.patchwire.Gtk.svg $(PREFIX)/share/icons/hicolor/scalable/apps/com.patchwire.Gtk.svg
	install -Dm644 data/com.patchwire.Gtk.png $(PREFIX)/share/icons/hicolor/256x256/apps/com.patchwire.Gtk.png
	@systemctl --user daemon-reload 2>/dev/null || true
	@systemctl --user enable patchwire.service --now 2>/dev/null || \
		echo "Note: could not enable systemd user service; run 'patchwire daemon' manually."
	@echo ""
	@echo "Installed successfully, launch Patchwire from your app menu."

uninstall:
	@systemctl --user disable --now patchwire 2>/dev/null || true
	rm -f $(PREFIX)/bin/patchwire
	rm -f $(PREFIX)/bin/patchwire-gtk
	rm -f $(SYSTEMD_DIR)/patchwire.service
	rm -f $(APPS_DIR)/patchwire.desktop
	rm -f $(PREFIX)/share/icons/hicolor/scalable/apps/com.patchwire.Gtk.svg
	rm -f $(PREFIX)/share/icons/hicolor/256x256/apps/com.patchwire.Gtk.png
	@systemctl --user daemon-reload 2>/dev/null || true

.PHONY: build install uninstall