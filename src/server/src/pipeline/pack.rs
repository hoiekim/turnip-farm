//! Build entry point (`src/pack.ts`).
//!
//! There is no Rust equivalent of this module: `pack.ts` bundles the Bun
//! server entry point into `build/server/bundle.js` with `Bun.build`. The
//! Rust server builds with `cargo build --bin turnip-farm-server`, and the
//! web client still builds separately (`bun run build` runs vite into
//! `build/client`, served from there by the static handler). This module
//! exists only so the module map mirrors the Bun layout and the decision is
//! recorded where a reader would look for it.
