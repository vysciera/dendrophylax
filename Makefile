.PHONY: build test lint static-image install
PREFIX ?= /usr/local

build:
	cargo build --release --locked

test:
	cargo test --locked

lint:
	cargo clippy --all-targets --locked -- -D warnings

static-image:
	docker build -f Dockerfile.static -t dendrophylax-static:local .

# Builds as you, installs with sudo.
install: build
	sudo deploy/bootstrap-pi.sh
