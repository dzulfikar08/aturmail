PREFIX ?= /usr/local
CARGO ?= cargo

.PHONY: build release test install uninstall run screenshots

build:
	$(CARGO) build -p overlook

release:
	$(CARGO) build --release --locked -p overlook

test:
	$(CARGO) test --workspace

run:
	$(CARGO) run -p overlook

install: release
	install -Dm755 target/release/aturmail $(DESTDIR)$(PREFIX)/bin/aturmail
	install -Dm644 packaging/com.atur.aturmail.desktop $(DESTDIR)$(PREFIX)/share/applications/com.atur.aturmail.desktop
	install -Dm644 packaging/com.atur.aturmail.metainfo.xml $(DESTDIR)$(PREFIX)/share/metainfo/com.atur.aturmail.metainfo.xml
	install -Dm644 branding/aturmail/aturmail-app-icon.svg $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/com.atur.aturmail.svg
	for s in 16 24 32 48 64 128 256 512; do \
		install -Dm644 branding/aturmail/aturmail-icon-$$s.png $(DESTDIR)$(PREFIX)/share/icons/hicolor/$${s}x$${s}/apps/com.atur.aturmail.png; \
	done
	-update-desktop-database $(DESTDIR)$(PREFIX)/share/applications 2>/dev/null
	-gtk-update-icon-cache -q $(DESTDIR)$(PREFIX)/share/icons/hicolor 2>/dev/null

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/aturmail \
		$(DESTDIR)$(PREFIX)/share/applications/com.atur.aturmail.desktop \
		$(DESTDIR)$(PREFIX)/share/metainfo/com.atur.aturmail.metainfo.xml \
		$(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/com.atur.aturmail.svg \
		$(DESTDIR)$(PREFIX)/share/icons/hicolor/*/apps/com.atur.aturmail.png

screenshots:
	@echo "scripts/capture-window.sh <profile-dir> <out.png> [keys]  (Hyprland; see llm-docs/overlook-native-app.md)"
