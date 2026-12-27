# Changelog

## v0.1.14 - 2026-12-27

### Fixed

- Keep search terms after `/d:`, `/all` and `/entire` switch the search location. The terms stay editable and apply when indexing finishes, even if a scan was already running.
- Report incomplete scans and recover cached matches only for unavailable locations. Keep fresh results for the remaining locations and preserve the last complete snapshot.
- Correct nested paths and folder search results when NTFS reports a parent directory after its children.
- Discard stale search results after `/track` and prevent delayed updates from changing the counts for a replacement index.

### Performance

- Buffer snapshot reads and writes while keeping the existing file format and atomic replacement.
- Keep the full searchable index in the search worker. The interface retains up to 600 preview rows.
- Prepare wildcard patterns once per query, reuse matching buffers and avoid scanning filenames twice during plain-text searches.
- Rank recent changes before copying the final `/latest` results. Follow parent-child links to update moved or deleted folders without scanning the entire volume for descendants.

The table shows median times from five paired local runs on 100,000 synthetic paths. The baseline includes the scope and indexing fixes above. The comparison isolates the optimization work within this release. Results vary with hardware, paths and query.

| Operation | Before | After |
| --- | ---: | ---: |
| Save a snapshot | 912.4 ms | 12.7 ms |
| Load a snapshot | 724.6 ms | 23.0 ms |
| Search for `*.rs` with no matches | 99.7 ms | 29.1 ms |
| Plain-text search with no matches | 10.1 ms | 6.0 ms |
| Select 600 `/latest` results from 100,000 eligible items | 8.7 ms | 0.8 ms |

### Verified

- All 76 regular tests passed in both debug and release builds.
- The separate live NTFS journal test passed. It covered file changes, moves across the search boundary, 128-file bursts, search updates, 15 seconds of idle polling without snapshot writes, cancellation and index replacement.
- Journal resets and drive disconnections were tested in simulations only.

## v0.1.13 - 2026-11-27

### Added

- Show the NTFSearch ASCII About banner for two seconds on the first visible startup frame, while indexing, search and commands continue working.
- Share the About banner and app information between the GPU and soft renderers. Opening `/about` manually keeps it visible until dismissed.
- Put a four-second offscreen startup GIF and static banner preview at the top of the README, retaining simulated-loading labels.

### Fixed

- Align ASCII banner rows as one multiline block in the GPU renderer.
- Prevent hidden privilege and Quick Start notices from intercepting commands while the startup banner is visible.

### Verified

- 54 regular tests passed, including startup timing, background index progress, hidden startup, manual About behavior and command handling.
- Both renderers were checked offscreen with elevated and fallback startup states.
- The startup GIF was decoded and verified as 30 frames totaling exactly 4,000 ms; the banner occupies its first two seconds.
- The optimized Windows executable compiled with the existing Rust toolchain and compiled dependencies; dependency versions are unchanged.
- Rust formatting and Git whitespace checks passed. No desktop or screen access was used.
- The separate live-USN integration test was not rerun for these startup/UI changes; its last successful run is recorded under v0.1.12.

## v0.1.12 - 2026-11-27

### Fixed

- Stop idle USN polling from generating its own filesystem changes by removing unused checkpoint and per-volume snapshot writes.
- Apply live changes through persistent path lookups and incremental memory accounting instead of repeatedly scanning and copying the full index.
- Cancel superseded indexing jobs and pending snapshot writes when the scope changes or the app exits.
- Key scope snapshots by their resolved roots so different folders or drive sets cannot reuse each other's cached index.
- Refresh results after reindexing while the search panel is hidden.
- Prevent Enter or Alt+Enter from acting on stale results after query edits, including text and Enter received in the same frame.
- Serialize snapshot writers and replace complete snapshots atomically; failed, cancelled or superseded writes preserve the previous snapshot.
- Size the panel for the selected result-row count within the available work area, and restore that count after fullscreen or full-height mode.
- Show file-open and reveal failures in the status message.
- Remove ordinary deleted files by direct lookup, avoiding a full volume-tree scan for every deletion.
- Keep the previous complete volume state when journal recovery is cancelled during reopening or rebuilding, and close unused handles.

### Added

- Headless live-USN regression coverage for file and folder changes, search updates, scope-boundary moves, burst changes, idle behavior, snapshots and cancellation.
- Isolated simulations for journal reset or lost history, drive disconnection/reconnection, failed rebuilds, cancellation and handle cleanup.

### Verified

- 51 regular tests passed, including 11 recovery simulations.
- The separate real-journal integration test passed, including a 128-file create/delete burst and 15 idle seconds without persistence feedback.
- The optimized Windows executable compiled with the existing Rust toolchain and compiled dependencies; no dependencies were changed.
- Rust formatting and Git whitespace checks passed.
- Recovery faults were simulated. Physical drive disconnection, real journal reset, GUI interaction, UAC and Explorer launches were not exercised.

## v0.1.11 - 2026-11-12

### Fixed

- Open search results through Windows ShellExecute instead of passing paths to `cmd`, preventing shell interpretation of file names.
- Removed incomplete search shortcuts that could omit substring, path, and Boolean matches.
- Update descendant paths when an indexed directory is renamed or moved.
- Preserve all indexed volumes and fallback results when an NTFS volume recovers.
- Resume USN tracking only when the original journal position is still available; otherwise rebuild the volume index.
- Fall back to directory walking for individual volumes that cannot use NTFS indexing, including when elevated. Mixed scopes report partial live tracking.
- Select the newest 600 `/latest` results across all matches while keeping batch storage bounded.
- Recognize `/rows:N` when executing the command.
- Make wildcard `?` match one Unicode character, including characters encoded with multiple UTF-8 bytes.

### Verified

- `rustfmt --edition 2021 --check src/main.rs`
- `git diff --check`
- 17 tests passed in a dependency-free harness; the full Cargo test suite was not run.
- `cargo build --release --locked`
- GUI and live Windows behavior were not validated.

## v0.1.10 - 2026-07-06

### Added

- Added boolean search operators with standalone `AND` and `OR` terms.
  - `invoice AND pdf` matches entries containing both terms.
  - `invoice OR receipt` matches entries containing either term.
  - `draft AND notes OR invoice AND pdf` is evaluated as `(draft AND notes) OR (invoice AND pdf)`.
- Added incomplete boolean-query handling so `AND`, `OR`, `name AND`, and `name OR` do not trigger a literal operator search.
- Added folder indexing and folder search results alongside files.
- Added a `[D]` folder marker in both GPU and soft renderer result lists.
- Added `/rows N` and `/rows:N` commands to resize the panel downward by visible result rows.

### Changed

- Live filesystem deltas now refresh the search worker corpus and current result set after file changes.
- `/up` now relaunches elevated using the current search scope instead of always switching to the current drive.
- Current-folder NTFS live indexing now opens the containing drive and filters live results back to the selected folder.
- `src/indexing_ntfs.rs` is now self-contained in the RustSearch crate instead of re-exporting source from the sibling native app.
- Search worker state was refactored to reduce argument complexity and improve cancellation/replacement readability.

### Fixed

- Fixed stale search results after live file creates, deletes, renames, or updates.
- Fixed non-empty searches not refreshing after live index changes.
- Fixed clippy warnings so `cargo clippy --all-targets --all-features -- -D warnings` passes.

### Verified

- `cargo fmt`
- `cargo test`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo build`
