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

.PHONY: desktop-build desktop-run desktop-demo desktop-gallery desktop-screenshots desktop-verify desktop-package
desktop-build:
	cargo build --locked --release --manifest-path engine/Cargo.toml --bin ballast-engine
	cd desktop && cargo build --locked --release
	cp engine/target/release/ballast-engine desktop/target/release/

desktop-run: desktop-build
	desktop/target/release/ballast-desktop

desktop-demo:
	cd desktop && cargo run --locked -- --demo

desktop-gallery:
	mkdir -p desktop/target/gallery
	cd desktop && cargo build --locked
	set -e; for view in welcome portfolio markets strategies activity analytics analyst research risk settings; do \
		desktop/target/debug/ballast-desktop --demo --page $$view --capture "$(CURDIR)/desktop/target/gallery/$$view.png"; \
	done

desktop-screenshots:
	cd desktop && cargo build --locked
	set -e; for view in portfolio markets; do \
		for theme in dark light; do \
			suffix=""; if [ "$$theme" = light ]; then suffix="-light"; fi; \
			desktop/target/debug/ballast-desktop --demo --page $$view --theme $$theme --scale 2 \
				--capture "$(CURDIR)/docs/assets/desktop-$$view$$suffix.png"; \
		done; \
	done

desktop-verify:
	set -e; for crate in ballast-protocol ballast-client desktop engine tui; do \
		(cd $$crate && cargo fmt --check && \
		cargo clippy --locked --all-targets -- -D warnings && \
		cargo test --locked --all-targets) || exit 1; \
	done

desktop-package: desktop-build
	bash ops/desktop/package.sh
