# Kestrel — AI Agent Entrypoint (`AGENTS.md`)

**STOP AND READ FIRST before editing any code in this repository:**

This repository maintains a structured **Obsidian Knowledge Vault ("Kestrel Brain")** in `vault/` so neither human developers nor AI agents lose architectural context across our ~68K+ line Rust + Android Kotlin codebase (9 Rust crates including our custom `kestrel-js` engine).

## Mandatory 60-Second Startup Sequence
1. Read `vault/00-Home/AI-Session-Bootstrap.md` (the 7 Hard Invariants & task-specific note matrix).
2. Read `vault/00-Home/Current-State-Dashboard.md` (latest verified test counts, memory metrics, commit, and active phase).
3. Read ONLY the 2–4 notes in `vault/` matching the subsystem you are modifying:
   - **Custom Rust JS Engine (`kestrel-js`)**: `vault/02-Crates/kestrel-js.md`, `vault/05-JS-Engine/MOC-Kestrel-JS.md`, `JS-Engine-Architecture-Spec.md`, `JS-Test262-Milestones.md`, `vault/04-ADRs/ADR-005-Custom-Rust-JS-Engine-Over-Boa.md`.
   - **Android / JNI**: `vault/03-Android/Android-Hybrid-Shell.md`, `JNI-23-Symbol-Contract.md`, `YouTube-Reddit-Compatibility-Checklist.md`, `vault/02-Crates/kestrel-android.md`.
   - **Browser Core (`net` / `engine` / `render`)**: `vault/01-Architecture/Hybrid-Dual-Engine-Architecture.md`, `Memory-Budget-And-Idle-RAM-Diet.md`, and the target `vault/02-Crates/<crate>.md`.
   - **Global Search (`search-core` / `crawler`)**: `vault/01-Architecture/Global-Search-Pipeline.md`, `vault/02-Crates/kestrel-search-core.md`, `vault/02-Crates/kestrel-crawler.md`.

## Mandatory Verification Gates Before Committing
```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
python3 scripts/verify_vault.py
```
If `android/` or `crates/kestrel-android/` changed:
```bash
./android/build_android.sh
```
Always update the affected note(s) in `vault/` and `vault/00-Home/Current-State-Dashboard.md` before finishing a milestone so the brain never drifts from reality.
