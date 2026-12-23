# plume-apple-platform-rs

The parts of `PlumeImpactor/plume-apple-platform-rs` that signing needs,
unchanged from commit `428b42f059bbf0b17104f9ad448b5dab3ef79f53` (20 December
2025). That repository, a fork of `indygreg/apple-platform-rs`, was deleted from
GitHub, so a computer without a cached copy could no longer build Impactor.

Each crate carries its own licence. The workspace is kept apart from
Impactor's (`exclude` in the root `Cargo.toml`) so that dependencies only its
tools and tests use stay out of our `Cargo.lock`.
