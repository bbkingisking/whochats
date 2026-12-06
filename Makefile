.PHONY: install simulator loading-animation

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
