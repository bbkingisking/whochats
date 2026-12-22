CARGO ?= cargo

.PHONY: install settings-defaults check-settings-defaults simulator simulator-tools loading-animation dummy

install:
	cargo build --release --locked --target-dir target
	install -Dm755 target/release/whochats "$(HOME)/bin/whochats"

settings-defaults check-settings-defaults:
	@set -eu; \
	temporary=$$(mktemp settings/default.yaml.XXXXXX); \
	trap 'rm -f "$$temporary"' EXIT; \
	$(CARGO) run --locked --quiet --bin whochats -- --print-default-settings > "$$temporary"; \
	if [ "$@" = check-settings-defaults ]; then \
		cmp settings/default.yaml "$$temporary"; \
	else \
		chmod 644 "$$temporary"; \
		mv "$$temporary" settings/default.yaml; \
	fi

# v4.13.0 has no outbound sticker transport in wx-dev. Patch a private copy
# of the locked workspace, leaving Cargo's checkout and the live hub untouched.
WX_WORKSPACE := target/simulator-source/packages/native-client-rust

$(WX_WORKSPACE)/.patched: simulator-stickers.patch Cargo.lock Makefile
	@set -eu; \
	manifest=$$(cargo metadata --locked --format-version 1 --filter-platform "$$(rustc -vV | sed -n 's/^host: //p')" | \
		jq -er '.packages[] | select(.name == "wechat-hub") | .manifest_path'); \
	mkdir -p "$(WX_WORKSPACE)"; \
	git -C "$$(dirname "$$manifest")/../.." archive --output="$(CURDIR)/target/simulator-source/workspace.tar" HEAD; \
	tar -xf target/simulator-source/workspace.tar -C "$(WX_WORKSPACE)"
	git apply --directory="$(WX_WORKSPACE)/crates" simulator-stickers.patch
	touch "$@"

simulator-tools: $(WX_WORKSPACE)/.patched
	cargo build --release --locked --no-default-features --bin wx-dev --manifest-path "$(WX_WORKSPACE)/crates/wechat-simulator/Cargo.toml" --target-dir target/simulator-build
	install -Dm755 target/simulator-build/release/wx-dev target/simulator-tools/bin/wx-dev

simulator: simulator-tools
	test ! -L ./simulator
	mkdir -p -m 700 ./simulator
	chmod 700 ./simulator
	WHOCHATS_WX_DEV="$(CURDIR)/target/simulator-tools/bin/wx-dev" WHOCHATS_SIMULATOR_DATA_DIR=./simulator cargo run --release --locked --features simulator

loading-animation:
	cargo run --release --locked --example loading-animation

dummy:
	cargo build --release --locked --bin whochats --target-dir target
	@set -eu; \
	dummy_dir=$$(mktemp -d /tmp/whochats-dummy.XXXXXX); \
	mkdir -m 700 "$$dummy_dir/data" "$$dummy_dir/config" "$$dummy_dir/cache" "$$dummy_dir/state"; \
	printf 'Dummy profile directory: %s\n' "$$dummy_dir"; \
	exec env \
		XDG_DATA_HOME="$$dummy_dir/data" \
		XDG_CONFIG_HOME="$$dummy_dir/config" \
		XDG_CACHE_HOME="$$dummy_dir/cache" \
		XDG_STATE_HOME="$$dummy_dir/state" \
		WHOCHATS_STATE_FILE="$$dummy_dir/state/whochats/client.json" \
		WHOCHATS_SIMULATOR_DATA_DIR="$$dummy_dir/simulator" \
		./target/release/whochats
