.PHONY: install simulator loading-animation dummy

install:
	cargo build --release --locked --target-dir target
	install -Dm755 target/release/whochats "$(HOME)/bin/whochats"

simulator:
	test ! -L ./simulator
	mkdir -p -m 700 ./simulator
	chmod 700 ./simulator
	WHOCHATS_SIMULATOR_DATA_DIR=./simulator cargo run --release --locked --features simulator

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
