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

.PHONY: desktop-build desktop-run desktop-demo desktop-gallery desktop-verify desktop-package
desktop-build:
	cargo build --locked --release --manifest-path engine/Cargo.toml --bin ballast-engine
	cargo build --locked --release --manifest-path desktop/Cargo.toml
	cp engine/target/release/ballast-engine desktop/target/release/

desktop-run: desktop-build
	desktop/target/release/ballast-desktop

desktop-demo:
	cargo run --locked --manifest-path desktop/Cargo.toml -- --demo

desktop-gallery:
	mkdir -p desktop/target/gallery
	cargo build --locked --manifest-path desktop/Cargo.toml
	for view in portfolio markets strategies activity analytics analyst research risk settings; do desktop/target/debug/ballast-desktop --demo --page $$view --capture "$(CURDIR)/desktop/target/gallery/$$view.png" || exit 1; done

desktop-verify:
	set -e; for crate in ballast-protocol ballast-client desktop engine tui; do \
		cargo fmt --manifest-path $$crate/Cargo.toml --check; \
		cargo clippy --manifest-path $$crate/Cargo.toml --locked --all-targets -- -D warnings; \
		cargo test --manifest-path $$crate/Cargo.toml --locked --all-targets; \
	done

desktop-package: desktop-build
	bash ops/desktop/package.sh
