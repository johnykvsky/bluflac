# Installs for the current user by default. For everyone:
#   make build && sudo make install PREFIX=/usr/local
PREFIX ?= $(HOME)/.local
BIN     = target/release/mkvrust
SHARE   = $(DESTDIR)$(PREFIX)/share

.DEFAULT_GOAL := help
.PHONY: help run build test lint icon fmt check install uninstall refresh clean

help: ## Show this list
	@awk -F ':.*## ' '/^[a-z]+:.*## / {printf "  make %-10s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

run: ## Build and open the window (make run DISC=disc.iso)
	cargo run --release --locked -- gui $(if $(DISC),"$(DISC)")

build: ## Build the optimised app
	cargo build --release --locked

test: ## Run all tests (needs ffmpeg with libbluray, and 7z)
	cargo test --locked

lint: ## Check formatting and common mistakes
	cargo fmt --all --check
	cargo clippy --all-targets --locked -- -D warnings

# Only needed after a change to the icon.
icon: ## Draw the window icon from the SVG (needs rsvg-convert)
	rsvg-convert -w 128 -h 128 data/mkvrust.svg -o data/mkvrust.png

fmt: ## Format the code
	cargo fmt --all

check: lint test ## What CI runs: do this before a push

# Doesn't build by itself, so that "sudo make install" never runs cargo as root.
install: ## Install the built app, menu entry and icon
	@test -x $(BIN) || { echo "Run 'make build' first."; exit 1; }
	install -Dm755 $(BIN) "$(DESTDIR)$(PREFIX)/bin/mkvrust"
	install -Dm644 data/mkvrust.svg "$(SHARE)/icons/hicolor/scalable/apps/mkvrust.svg"
	install -d "$(SHARE)/applications"
	sed 's|^Exec=mkvrust|Exec=$(PREFIX)/bin/mkvrust|' data/mkvrust.desktop > "$(SHARE)/applications/mkvrust.desktop"
	@$(MAKE) --no-print-directory refresh

uninstall: ## Remove what install added (the config is kept)
	rm -f "$(DESTDIR)$(PREFIX)/bin/mkvrust" "$(SHARE)/applications/mkvrust.desktop" \
	  "$(SHARE)/icons/hicolor/scalable/apps/mkvrust.svg"
	@$(MAKE) --no-print-directory refresh

# Tells the desktop about the change. Skipped for staged installs. An icon cache
# is only updated if there is one: a new one would hide icons added later.
refresh:
	@if [ -z "$(DESTDIR)" ]; then \
	  update-desktop-database -q "$(SHARE)/applications" 2>/dev/null; \
	  if [ -f "$(SHARE)/icons/hicolor/icon-theme.cache" ]; then gtk-update-icon-cache -qtf "$(SHARE)/icons/hicolor"; fi; \
	  touch "$(SHARE)/icons/hicolor" 2>/dev/null; \
	fi; true

clean: ## Delete build files (target/)
	cargo clean
