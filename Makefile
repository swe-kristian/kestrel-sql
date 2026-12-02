CARGO ?= cargo

.PHONY: build test bench lint fmt clean pg-compare

build:
	$(CARGO) build --release

test:
	$(CARGO) test

bench:
	$(CARGO) bench --bench micro -- --warm-up-time 1 --measurement-time 2
	$(CARGO) bench --bench tpch -- --warm-up-time 1 --measurement-time 2

lint:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets -- -D warnings

fmt:
	$(CARGO) fmt

pg-compare:
	$(CARGO) run --release --example tpch_plans -- 0.01 docs/plans/kestrel
	$(CARGO) run --release --example tpch_export -- 0.01 /tmp/kestrel-tpch
	python3 scripts/pg_compare.py

clean:
	$(CARGO) clean
	rm -rf /tmp/kestrel-tpch
