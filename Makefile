.PHONY: install

install:
	cargo build --release --locked --target-dir target
	install -Dm755 target/release/whochats "$(HOME)/bin/whochats"
