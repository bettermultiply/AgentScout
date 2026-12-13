.PHONY: all frontend pi-deps install uninstall purge check-active-runs test-fast test test-priv test-firecracker test-nle

BINDIR ?= $(HOME)/.local/bin
DATADIR ?= $(HOME)/.local/share/ascout
CONFIGDIR ?= $(HOME)/.config/ascout
PI_ROOT ?= $(shell if test -d "$(abspath ../pi)"; then printf '%s' "$(abspath ../pi)"; fi)

NODE_UNIT_TESTS = tests/pi-asc-proxy.mjs tests/pi-eec.mjs tests/pi-access.mjs tests/pi-notification-adapter.mjs tests/pi-notification.mjs tests/pi-history-regressions.mjs tests/pi-standalone-continuation.mjs tests/pi-prediction-result.mjs tests/pi-action-progress.mjs tests/pi-salvage-model-output.mjs
NODE_PORTABLE_E2E = tests/pi-filesystem-tools.mjs tests/executable-backend-cancellation.mjs tests/coding-policy-e2e.mjs tests/policy-decision-e2e.mjs tests/policy-requirements-e2e.mjs tests/pi-fast-speculation.mjs tests/pi-post-ascout-handoff.mjs tests/dsh-resume.mjs
REPLAY_VERIFY = tools/replay/verify/b1.ts tools/replay/verify/native.ts tools/replay/verify/b1-pi.ts

all: frontend pi-deps
	cargo build

frontend: webui/node_modules/.install-stamp
	cd webui && npm run build

webui/node_modules/.install-stamp: webui/package.json webui/package-lock.json
	cd webui && npm ci
	touch $@

pi-deps: instrumentation/core/node_modules/.install-stamp

instrumentation/core/node_modules/.install-stamp: instrumentation/core/package.json instrumentation/core/package-lock.json
	npm ci --prefix instrumentation/core
	touch $@

# Fast deterministic checks: no Runtime, filesystem privilege, NLE, or real model.
test-fast:
	PYTHONPATH=policy_lib:. python3 -B -m unittest tests/policy-info-match.py tests/test_embedding.py
	node --test $(NODE_UNIT_TESTS)
	@for file in $(REPLAY_VERIFY); do node "$$file"; done

# Portable repository validation. NLE, privileged btrfs, and Firecracker are explicit targets.
test: frontend pi-deps
	cargo build
	cargo test --lib
	cargo test --tests
	$(MAKE) test-fast
	node --test $(NODE_PORTABLE_E2E)

test-priv:
	scripts/priv-check.sh

test-firecracker:
	cargo test --test firecracker_e2e -- --ignored --test-threads=1

test-nle:
	@if test ! -x ../.venv-nle/bin/python; then echo 'NLE environment missing: expected ../.venv-nle/bin/python' >&2; exit 1; fi
	../.venv-nle/bin/python -B tests/nle-initialization.py
	node --test tests/authority-filesystem.mjs tests/resume-ended.mjs tests/predictor-fact-e2e.mjs

install: frontend pi-deps
	@set -eu; \
	if test -z "$(PI_ROOT)" || test ! -d "$(PI_ROOT)"; then \
		echo "Pi source root is required for installation. Run PI_ROOT=/path/to/pi make install." >&2; \
		exit 1; \
	fi
	cargo build --release
	@set -eu; \
	mkdir -p "$(BINDIR)" "$(DATADIR)/policies" "$(DATADIR)/runs" "$(DATADIR)/instrumentation/pi" "$(DATADIR)/instrumentation/dsh" "$(DATADIR)/instrumentation/core" "$(CONFIGDIR)"; \
	install -m 755 target/release/ascout-control-plane "$(BINDIR)/ascout-control-plane"; \
	install -m 755 target/release/ascout-runtime-adapter "$(BINDIR)/ascout-runtime-adapter"; \
	install -m 755 target/release/ascout-fs-holder "$(BINDIR)/ascout-fs-holder"; \
	ln -sfn ascout-control-plane "$(BINDIR)/ascout"; \
	cp -a assets/policy/. "$(DATADIR)/policies/"; \
	cp -a instrumentation/pi/. "$(DATADIR)/instrumentation/pi/"; \
	cp -a instrumentation/dsh/. "$(DATADIR)/instrumentation/dsh/"; \
	cp -a instrumentation/core/. "$(DATADIR)/instrumentation/core/"; \
	if test -e "$(CONFIGDIR)/config.toml"; then echo "Keeping existing config $(CONFIGDIR)/config.toml"; else \
		sed -e 's|^policy_dir = .*|policy_dir = "$(DATADIR)/policies"|' \
		    -e 's|^runs_dir = .*|runs_dir = "$(DATADIR)/runs"|' \
		    -e 's|^log_path = .*|log_path = "$(DATADIR)/ascout.log"|' \
		    -e 's|^# pi_root = .*|pi_root = "$(PI_ROOT)"|' \
		    -e 's|^pi_root = .*|pi_root = "$(PI_ROOT)"|' config.example.toml > "$(CONFIGDIR)/config.toml"; \
		echo "Created $(CONFIGDIR)/config.toml"; fi

check-active-runs:
	@set -eu; \
	runs="$(DATADIR)/runs"; \
	if test -f "$(CONFIGDIR)/config.toml"; then configured=$$(sed -n 's|^[[:space:]]*runs_dir[[:space:]]*=[[:space:]]*"\([^"]*\)".*|\1|p' "$(CONFIGDIR)/config.toml" | head -n1); \
		test -z "$$configured" || runs="$$configured"; fi; \
	case "$$runs" in ~/*) runs="$(HOME)/$${runs#~/}";; esac; \
	if test -d "$$runs"; then for lock in "$$runs"/run-*/run.lock; do \
		test -e "$$lock" || continue; \
		if flock -n "$$lock" -c true 2>/dev/null; then :; else echo "Active AScout run holds $$lock" >&2; exit 1; fi; \
	done; fi

uninstall: check-active-runs
	@rm -f "$(BINDIR)/ascout" "$(BINDIR)/ascout-control-plane" "$(BINDIR)/ascout-runtime-adapter" "$(BINDIR)/ascout-fs-holder"; \
	rm -rf "$(DATADIR)/policies" "$(DATADIR)/instrumentation"; \
	echo "Removed AScout binaries and installed policies. Configuration and runs were kept."

purge: check-active-runs
	@$(MAKE) uninstall BINDIR="$(BINDIR)" DATADIR="$(DATADIR)" CONFIGDIR="$(CONFIGDIR)"; \
	rm -rf "$(CONFIGDIR)" "$(DATADIR)"; \
	echo "Removed AScout configuration, logs, policies, and runs."
