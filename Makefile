BIN          := mailhook
PREFIX       ?= $(HOME)/.local
INSTALL_DIR  := $(PREFIX)/bin
STATE_DIR    := $(PREFIX)/var/$(BIN)
TARGET       := target/release/$(BIN)

CARGO        ?= cargo
# Stamped into `mailhook version`.
export MAILHOOK_VERSION ?= $(shell git describe --tags --always --dirty 2>/dev/null || echo dev)
export MAILHOOK_COMMIT  ?= $(shell git rev-parse --short HEAD 2>/dev/null || echo none)
export MAILHOOK_DATE    ?= $(shell date -u +%Y-%m-%dT%H:%M:%SZ)

.PHONY: all build install uninstall reinstall clean run test lint fmt snapshot bench help

all: build

build:
	$(CARGO) build --release

install: build
	@mkdir -p $(INSTALL_DIR) $(STATE_DIR)/run $(STATE_DIR)/log
	@install -m 0755 $(TARGET) $(INSTALL_DIR)/$(BIN)
	@echo "installed: $(INSTALL_DIR)/$(BIN)"
	@case ":$$PATH:" in \
	  *":$(INSTALL_DIR):"*) ;; \
	  *) echo "WARNING: $(INSTALL_DIR) is not on PATH. Add this to your shell rc:"; \
	     echo "         export PATH=\"$(INSTALL_DIR):\$$PATH\"" ;; \
	esac
	@echo "next:  mailhook start     # then open http://127.0.0.1:7791/"

reinstall: uninstall install

uninstall:
	@rm -f $(INSTALL_DIR)/$(BIN)
	@echo "removed: $(INSTALL_DIR)/$(BIN)"
	@echo "state directory left intact at $(STATE_DIR) — remove manually if desired"

clean:
	$(CARGO) clean
	@rm -rf dist bench/.legacy bench/mailhook-go bench/loadgen/loadgen

run: build
	./$(TARGET) serve

test:
	$(CARGO) test

lint:
	$(CARGO) fmt --check
	$(CARGO) clippy --release -- -D warnings

fmt:
	$(CARGO) fmt

snapshot:
	goreleaser release --snapshot --clean

# Go vs Rust: builds the Go version from the legacy-go branch, checks both
# answer identically, then benchmarks them (needs Go and Python 3).
bench: build
	@git fetch -q origin legacy-go
	@rm -rf bench/.legacy && mkdir -p bench/.legacy
	git archive origin/legacy-go | tar -x -C bench/.legacy
	cd bench/.legacy && go build -trimpath -ldflags="-s -w" -o ../mailhook-go ./cmd/mailhook
	cd bench && go build -o loadgen/loadgen ./loadgen
	python3 bench/parity.py bench/mailhook-go $(TARGET)
	python3 bench/bench.py bench/mailhook-go $(TARGET) bench/loadgen/loadgen

help:
	@echo "Targets:"
	@echo "  make build      - cargo build --release ($(TARGET))"
	@echo "  make install    - build + copy to $(INSTALL_DIR)"
	@echo "  make reinstall  - uninstall + install"
	@echo "  make uninstall  - remove installed binary (state dir kept)"
	@echo "  make run        - build + run in foreground"
	@echo "  make test       - cargo test"
	@echo "  make lint       - rustfmt check + clippy"
	@echo "  make bench      - parity check + benchmark against the legacy Go build"
	@echo "  make snapshot   - local release build into ./dist (needs goreleaser, zig, cargo-zigbuild)"
	@echo "  make clean      - remove build artifacts"
	@echo ""
	@echo "Override install prefix:"
	@echo "  make install PREFIX=/opt/local"
