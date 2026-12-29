run:
	cargo run

test:
	cargo test

seed:
	cargo run -- seed

release:
	cargo build --release

docker:
	docker compose up -d --build

.PHONY: run test seed release docker
