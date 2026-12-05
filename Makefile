.PHONY: install simulator

install:
	cargo build --release --locked --target-dir target
	install -Dm755 target/release/whochats "$(HOME)/bin/whochats"

simulator:
	test ! -L ./simulator
	mkdir -p -m 700 ./simulator
	chmod 700 ./simulator
	cargo run --release --locked --features simulator -- --simulator-data-dir ./simulator --simulator-contacts 250
