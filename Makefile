.PHONY: fmt lint test check secret-scan schema-check

fmt:
	cargo fmt --manifest-path engine/Cargo.toml
	cargo fmt --manifest-path tui/Cargo.toml

lint:
	cargo clippy --manifest-path engine/Cargo.toml --all-targets -- -D warnings
	cargo clippy --manifest-path tui/Cargo.toml --all-targets -- -D warnings

schema-check:
	python3 tests/check_schemas.py

test: schema-check
	cargo test --manifest-path engine/Cargo.toml --all-targets
	cargo test --manifest-path tui/Cargo.toml --all-targets

secret-scan:
	gitleaks detect --source . --config .gitleaks.toml --redact --verbose
	gitleaks detect --no-git --source . --config .gitleaks.toml --redact --verbose

check:
	cargo fmt --manifest-path engine/Cargo.toml --check
	cargo fmt --manifest-path tui/Cargo.toml --check
	$(MAKE) lint
	$(MAKE) test
	$(MAKE) secret-scan
