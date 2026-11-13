# Convenience wrapper around cargo for building, testing and installing.
#   make && sudo make install PREFIX=/usr

PREFIX      ?= /usr/local
BINDIR      ?= $(PREFIX)/bin
DATADIR     ?= $(PREFIX)/share
MANDIR      ?= $(DATADIR)/man
DOCDIR      ?= $(DATADIR)/doc/waysuspend
SYSCONFDIR  ?= $(if $(filter /usr,$(PREFIX)),/etc,$(PREFIX)/etc)
USERUNITDIR ?= $(PREFIX)/lib/systemd/user
DESTDIR     ?=
CARGO       ?= cargo
FEATURES    ?=
CARGOFLAGS  ?= --locked $(if $(FEATURES),--no-default-features --features "$(FEATURES)")

BIN := target/release/waysuspend

.PHONY: all test check integration install uninstall clean

all: $(BIN)

$(BIN): Cargo.toml Cargo.lock $(wildcard src/*.rs src/backend/*.rs)
	$(CARGO) build --release $(CARGOFLAGS)

test:
	$(CARGO) test $(CARGOFLAGS)

check:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets $(CARGOFLAGS) -- -D warnings

# Needs sway, labwc, kwin_wayland, Xvfb/openbox/xterm/xdotool, dbus-daemon
integration:
	$(CARGO) build --release --bins --examples $(CARGOFLAGS)
	python3 tests/integration.py --build target/release -v

install: $(BIN)
	install -Dm755 $(BIN) $(DESTDIR)$(BINDIR)/waysuspend
	install -Dm644 doc/waysuspend.1 $(DESTDIR)$(MANDIR)/man1/waysuspend.1
	install -Dm644 data/waysuspend.conf $(DESTDIR)$(DOCDIR)/examples/waysuspend.conf
	install -Dm644 data/waysuspend.desktop $(DESTDIR)$(SYSCONFDIR)/xdg/autostart/waysuspend.desktop
	install -d $(DESTDIR)$(USERUNITDIR)
	sed 's|@BINDIR@|$(BINDIR)|g' data/waysuspend.service > $(DESTDIR)$(USERUNITDIR)/waysuspend.service
	chmod 644 $(DESTDIR)$(USERUNITDIR)/waysuspend.service

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/waysuspend $(DESTDIR)$(MANDIR)/man1/waysuspend.1 \
	      $(DESTDIR)$(DOCDIR)/examples/waysuspend.conf \
	      $(DESTDIR)$(SYSCONFDIR)/xdg/autostart/waysuspend.desktop \
	      $(DESTDIR)$(USERUNITDIR)/waysuspend.service

clean:
	$(CARGO) clean
