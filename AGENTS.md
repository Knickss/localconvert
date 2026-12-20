# Project guidelines

## Code and architecture

- Use TypeScript; avoid `any` unless a documented boundary requires it.
- Prefer existing components and utilities before adding dependencies or duplicate abstractions.
- Do not change generated files or lockfiles unless the related dependency or configuration change requires it.
- Keep changes focused on the requested feature; do not perform unrelated refactors.
- After code changes, run relevant linting, type-checking, and targeted tests where available (e.g., frontend type-checking/linting and Rust `cargo check` / `cargo test`).

## LocalConvert & cross-platform rules

- Read `docs/VISION.md` and `docs/ARCHITECTURE.md` before making architectural, format-scope, or dependency changes, and append new cross-platform caveats or decisions to the Living Agent Log in `docs/ARCHITECTURE.md`.
- Keep the application strictly offline: never introduce network requests, telemetry, analytics, or cloud fallbacks.
- Treat user files safely: never overwrite, mutate, or delete original input files in place unless the tool is explicitly destructive (such as the file shredder) and confirmed by the user. Always purge temporary or staging files on completion, error, or cancellation.
- Keep all portable conversion and processing logic inside `crates/toolkit-core` with zero `tauri` or Windows-only dependencies so Android compilation remains intact.
- Follow the Zero-Byte IPC rule: exchange file descriptors/handles, job metadata, and progress events across Tauri IPC—never raw file bytes or Base64 file payloads.
- Do not rely on desktop-only CLI subprocesses for core functionality; use portable Rust crates or NDK-compatible FFI libraries in `toolkit-core`, and keep optional desktop-only adapters isolated in `crates/toolkit-desktop-ext`.
- Isolate OS-specific frontend interactions (file pickers, reveal/share, drag-and-drop/share intents) behind the frontend platform bridge, and avoid hover-only or right-click-only interactions so both Windows and Android remain first-class.

## UI design

- Favor purposeful page composition over a default grid of identical cards. Use layouts that reflect the task and content hierarchy.
- Use borders sparingly: add them only when they clarify grouping, separation, state, or interaction.
- Avoid decorative gradients by default. Use them only when they support the product’s established visual language.
- Do not wrap every section in a rounded container. Prefer whitespace, typography, and subtle background contrast to establish grouping first.
- Establish clear typography roles for page titles, section headings, body text, labels, and supporting information. Avoid arbitrary font sizes and weights.
- Create a strong visual hierarchy through spacing, alignment, size, contrast, and emphasis; primary actions and important information should be immediately identifiable.
- Reuse established design patterns, spacing, typography, colors, and interaction behavior throughout the app.
- Prioritize readability, accessibility, responsive behavior, and task completion over visual novelty.

## Git safety

- Do not create commits, push branches, or open pull requests unless explicitly requested.
- Never force-push or rewrite existing commits unless explicitly instructed.
- Do not stage, modify, or include unrelated files in a commit.
- Preserve pre-existing user changes; do not discard, revert, or overwrite them without explicit approval.

## Commit messages

Write commit messages the way a teammate would: human, specific, and focused on the outcome. Do not paste auto-generated essays that narrate the diff, and do not squash a multi-part change into one vague slogan.

- Use an imperative subject that names the change. Keep it to one line, but do not pad or truncate to a 50–72 character cap.
- Focus on *why* and the user- or system-visible result, not a play-by-play of files, hooks, helpers, or field lists. Reviewers can see those in the diff.
- Match the length to the change: a small, single-outcome edit can be one sentence. A larger implementation should use a subject plus a 1–4 sentence body that names each distinct behavior.
- Do not name implementation details (`useSyncExternalStore`, `persistDraft`, and similar) unless the commit is specifically about that API.
- After any implementation (Agent, Plan → Build, or executing a plan), the final chat reply must include a ready-to-paste commit message. This is a required wrap-up, not optional, even if the plan did not list it. Do not suggest a commit message in Ask mode or while only discussing a plan.
- Suggesting a commit message is not creating a commit. Do not commit unless the user asks.

Example for a multi-part change:

```
Add batch document conversion queue with cancellation and staging cleanup

Users can queue multiple documents for parallel offline conversion and monitor live per-file progress. Canceling an active job stops conversion immediately and removes any temporary staging files left on disk.
```
