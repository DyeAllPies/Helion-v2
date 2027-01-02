.PHONY: build-rust lint-rust check-rust clean \
        test-dashboard lint-dashboard test-all lint-all \
        test-e2e test-e2e-headed test-e2e-ui check check-full verify-repo \
        docker-smoke

# ── Rust ──────────────────────────────────────────────────────────────────────

build-rust:
	cargo build --release --workspace

build-rust-debug:
	cargo build --workspace

test-rust:
	cargo test --workspace

lint-rust:
	cargo clippy --workspace --all-targets -- -D warnings

# test-rust-docker: last-local-check gate for the Rust workspace, same tier
# as test-e2e — run once before pushing a finished rust-rewrite
# phase/crate, not per-iteration. Required on Windows since
# crates/helion-runtime is Unix-only and can't build natively there.
test-rust-docker:
	./scripts/test-rust-docker.sh

# ── Dashboard ─────────────────────────────────────────────────────────────────

test-dashboard:
	cd dashboard && "$(MAKE)" test

lint-dashboard:
	cd dashboard && "$(MAKE)" lint

test-e2e:
	./scripts/run-e2e.sh

test-e2e-headed:
	./scripts/run-e2e.sh --headed

test-e2e-ui:
	./scripts/run-e2e.sh --ui

# ── combined ──────────────────────────────────────────────────────────────────

check-rust:
	./scripts/rust-docker-check.sh

# check: local pre-push validation.
#
# Runs, in order:
#   - Rust build, clippy and tests (scripts/rust-docker-check.sh, in Docker:
#     helion-runtime does not build natively on Windows)
#   - Repo hygiene (shell-script exec bits)
#   - Angular lint + tests + coverage gate
#   - Docs lint
#
# Calls ng directly to avoid sub-make path issues on Windows.
#
# Angular coverage thresholds are enforced by scripts/check-dashboard-coverage.sh
# because @angular-devkit/build-angular:karma ignores karma.conf.js
# `check:` blocks.
check: check-rust verify-repo
	cd dashboard && npx ng lint
	cd dashboard && npx ng test --watch=false --browsers=ChromeHeadless --code-coverage
	./scripts/check-dashboard-coverage.sh
	./scripts/docs-lint.sh
	@echo ""
	@echo "==> All local checks passed (Rust build + clippy + test, Angular lint + test + coverage, docs lint, repo hygiene)."
	@echo ""
	@echo "NOTE: E2E tests are NOT part of \`make check\` (they take ~3 min and need Docker)."
	@echo "If this change touches infrastructure (docker-compose*, Dockerfile*, .github/workflows,"
	@echo "scripts/run-e2e.sh, or anything the cluster startup depends on), run \`make check-full\`"
	@echo "before pushing — that adds the Playwright E2E suite."

# check-full: check + the full Playwright E2E suite. Use this before pushing
# changes that affect how the cluster boots or how the dashboard integrates
# with the coordinator (compose files, Dockerfiles, CI workflow, cluster env
# vars). The CI e2e job has historically been the first place such drift
# surfaces; running check-full locally eliminates the round-trip.
check-full: check test-e2e
	@echo ""
	@echo "==> All local checks passed, including Playwright E2E."

# verify-repo: exec-bit checks on tracked shell scripts. Cheap, part of the
# default `make check`.
verify-repo:
	./scripts/verify-repo-hygiene.sh

# docker-smoke: build the coordinator container image. This catches a
# manifest or Cargo.lock drift that the image build hits (it copies only
# Cargo.toml, Cargo.lock, proto/ and crates/). Run before pushing a dep change.
#
# Uses Docker's default layer cache so the build matches CI's behaviour
# (CI uses `cache-from: type=gha`). For a fully pristine repro, add
# `--no-cache --pull` to the docker build command manually.
docker-smoke:
	@echo "==> Building Dockerfile.coordinator-rust..."
	docker build -f Dockerfile.coordinator-rust -t helion-coordinator:smoke .
	@echo "==> Smoke build passed."

test-all: test-rust test-dashboard test-e2e
	@echo ""
	@echo "==> All test suites passed (Rust + Angular + E2E)."

lint-all: lint-rust lint-dashboard
	@echo ""
	@echo "==> All lint checks passed."

# ── clean ─────────────────────────────────────────────────────────────────────

clean:
	cargo clean
