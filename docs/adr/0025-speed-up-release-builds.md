# 0025. Speed up release and pre-release builds

Date: 2026-12-22

Status: Proposed

## Context

After caching release dependencies ([ADR-0022](0022-release-dependency-cache.md))
and building release trees ahead of time on `main`
([ADR-0024](0024-release-builds-on-main.md)), warm-cache `release-plz.yml` runs
still took 374 seconds wall clock (run `51121908434`) and pull request
`release.yml` runs took 357 seconds (run `51120936974`):

- `x86_64-pc-windows-msvc`: 321-326s total (`cargo build --profile dist`: 232-271s)
- `x86_64-unknown-linux-gnu`: 208-231s total (`cargo build`: 151-154s,
  `.cargo-lane/golden-setup.sh`: 18-37s, `.deb`/`.rpm` packaging: 21-23s)
- `aarch64-apple-darwin`: 197-204s total (`cargo build`: 168-171s)
- Serial workflow hops (`plan-release-build` and `release-build-ready`): ~23s

Profiling `[profile.dist]` (`lto = "thin"`, `codegen-units = 4`, `opt-level = 3`)
on 4 local cores (`taskset -c 0-3`) with `RUSTC_BOOTSTRAP=1` and `-Ztime-passes`
showed:

- 4-core warm rebuild of all five workspace crates took **255.97s**
  (`opendyv-platform` 49.4s, `opendyv-app` 199.3s).
- **`LLVM_thinlto` in `opendyv-app` took 150.88s of 190.05s (79.4%)**,
  re-optimizing embedded bitcode across all dependencies on every change.
- Linux `release-build.yml` installed `libclang-dev` (~311 MB) before checking
  the cache even when `bindgen` never ran, invoked `apt-get` a second time for
  `dpkg-dev rpm cpio`, and ran `dpkg-deb` and single-threaded XZ `rpmbuild`
  (~17s alone) serially.

Benchmarking candidate `[profile.dist]` profiles on 4 local cores against real
OpenDYV media hot paths (40 frames of 1080p->720p `H264ScreenCapturer` resize +
OpenH264 encode, 60 iterations of 1080p 4-region `paint_region_preview` privacy
masking, 500 frames of 44.1->48 kHz `StereoResampler` + `OpusAudioEncoder`, and
30 CLI dry-run invocations) revealed two critical constraints specific to
OpenDYV:

1. Setting `opt-level = "s"` on `opendyv-platform` disabled auto-vectorization
   in the privacy pixel-masking loop, slowing 1080p masking 5.4x (0.035 ms ->
   0.189 ms).
2. Setting `lto = "off"` disabled intra-crate ThinLTO across codegen units in
   `openh264` and `fast_image_resize`, slowing 1080p->720p H.264 encode by
   27-31% (18.58 ms -> 23.58-24.29 ms/frame).

Using `lto = false` (intra-crate ThinLTO only, zero cross-crate LTO, no
embedded bitcode in `.rlib`s) with `opt-level = "s"` on the workspace root,
`codegen-units = 16`, and `opt-level = 3` on external dependencies (`"*"`),
`opendyv-platform`, and `opendyv-transceiver` eliminated the cross-crate
ThinLTO bottleneck with zero runtime regression:

| Profile | 4-core warm rebuild | Binary (gzip) | Video encode | 1080p mask | Audio + Opus | CLI dry-run p50 |
| --- | --- | --- | --- | --- | --- | --- |
| Baseline (`lto="thin", cgu=4, opt=3`) | 255.97s | 39.27 MiB (16.08 MiB) | 18.58 ms | 0.035 ms | 62.2 us | 2.88 ms |
| Hybrid `lto="off"`, `opt="s"` everywhere | 43.80s (-82.9%) | 40.24 MiB (15.58 MiB) | 28.75 ms | 0.189 ms | 66.9 us | 4.89 ms |
| Hybrid `lto="off"`, `platform=3` | 72.25s (-71.8%) | 41.67 MiB (16.24 MiB) | 23.94 ms | 0.035 ms | 58.7 us | 3.79 ms |
| **Chosen (`lto=false`, `cgu=16`, `opt="s"`, `*`/`platform`/`transceiver`=3)** | **40.3-41.0s (-84%)** | **39.64 MiB (15.95 MiB)** | **17.58 ms** | **0.035 ms** | **57.2 us** | **2.52 ms** |

## Decision

1. **Hybrid `[profile.dist]` in `Cargo.toml`.** Set `opt-level = "s"`,
   `strip = true`, `lto = false`, `codegen-units = 16`, and override
   `[profile.dist.package."*"]`, `opendyv-platform`, and `opendyv-transceiver`
   to `opt-level = 3`. This eliminates cross-crate ThinLTO and embedded `.rlib`
   bitcode while keeping intra-crate ThinLTO and full `opt-level = 3`
   optimization on every media, capture, privacy-masking, audio, and WebRTC
   hot path.
2. **Fold release planning into `release-pr`.** Run `release_ahead.py plan`
   (with explicit `RELEASE_AHEAD_PUSH: ${{ github.sha }}`) and upload the
   `release-tree-<tree>` marker inside `release-pr`, removing the
   `plan-release-build` and `release-build-ready` jobs from `release-plz.yml`.
   Planning, the marker, `release-build` and `dist-cache` still run when the
   release-plz refresh fails, as they did in separate jobs. The `release-pr`
   job still reports the failure, and `find` accepts a build that such a job
   planned once its marker exists.
   Update `release_ahead.py` to scan `release-plz-*` branches newest-first,
   fail fast on an incompatible tree marker, expired artifacts, or completed
   jobs missing their archive, ignore skipped `dist-cache` jobs when checking
   build completion, and re-read artifacts once to avoid upload-completion
   races.
3. **Lean Linux cache-hit setup and parallel packaging.** Run
   `Swatinem/rust-cache@v2` before Linux `apt-get` in `release-build.yml`. On
   exact cache hits, install only the five directly linked `DT_NEEDED` `-dev`
   packages (`libasound2-dev`, `libdbus-1-dev`, `libpipewire-0.3-dev`,
   `libxdo-dev`, `libxkbcommon-dev`) plus `dpkg-dev rpm cpio` with
   `--no-install-recommends` (skipping `libclang-dev` since `bindgen` does not
   run). In `.github/scripts/package-linux.sh`, build and verify `.deb` and
   `.rpm` in parallel and enable multithreaded standard XZ payloads
   (`w2T0.xzdio`) in `rpmbuild`.
4. **Use preinstalled `lld-link` on Windows.** Configure `lld-link` and Windows
   SDK `mt.exe` (for `/MANIFEST:EMBED`) via `.github/actions/setup-windows-linker`
   before `Swatinem/rust-cache@v2` in both `release-build.yml` and
   `release-plz.yml` (`dist-cache`) so both jobs share the same cache key.
5. **Drop `mold` on Linux.** Local `-Ztime-passes` showed `ld.bfd` linked the
   stripped `lto = false` binary in 0.41s vs 0.12s for `mold`, smaller than the
   1-2s cost of installing `mold` on the runner.

## Consequences

- Warm-cache 4-core local `dist` rebuilds drop from **256s to 40.5s (-84%)**
  with a smaller gzipped binary (15.95 MiB vs 16.08 MiB) and no runtime
  regression on video encode, privacy masking, audio/Opus, or CLI latency.
- `Swatinem/rust-cache@v2` does not hash `Cargo.toml` profile tables on its
  own (verified during PR testing, where Linux and macOS matched the old
  `lto = "thin"` cache and recompiled dependencies). Both `release-build.yml`
  and `release-plz.yml` (`dist-cache`) therefore hash `[profile.release]` and
  `[profile.dist]` into `DIST_PROFILE_HASH` and pass
  `env-vars: DIST_PROFILE_HASH` to `Swatinem/rust-cache@v2`, so release version
  bumps keep hitting the cache while profile changes cleanly rotate to new
  bitcode-free caches.
- Removing `plan-release-build` and `release-build-ready` cuts two serial
  runner hops from every `release-plz.yml` run while keeping `dist-cache`
  working on pushes without a release bump.
