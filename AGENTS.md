# Backwards compatibility
- Wire format backwards compatibility should be maintained, but there are no external users of this library or application at the moment and backwards compatibility SHOULD NOT be a goal until a public-facing 0.5 release is made.

# Readability in OpenDisplay

- Remember the KISS principle: “Keep It Simple, Stupid”. It claims that “most systems work best if they are kept simple rather than made complicated; therefore, simplicity should be a key goal in design, and unnecessary complexity should be avoided”.  Reuse, idiomatic Rust design patterns, and composition aid this goal.  Keep responsibilities separate.  But it must NOT be simpler than it needs to be.  Accomplish the mission.
- Use the protocol's terms for commands, fields, statuses, and phases. Name wire values when the reader would otherwise need to look up a number. Use the generated constants in production code when they express the correct meaning. When a byte means different things in different contexts, name it for its meaning in that context. For example, `0xFE` can mean authentication required or frame too large, depending on the response envelope.
- Do not introduce protocol magic numbers in production code. Use generated protocol constants when available; otherwise define a named constant next to the implementation and cite or test its pinned wire meaning. Avoid positional tuples for decisions with multiple meanings; use named fields or a small helper so opcode, prefix length, data length, limits, and wire version remain evident at the call site.
- Make parsing steps visible. Read named fields with the checked wire cursors, and keep byte order explicit. Extract a format rule into a small helper when the name explains the rule more clearly than an inline expression. Keep failure and cursor advancement easy to follow.
- For incremental encoders, use checked arithmetic for record lengths, cursor positions, and mandatory trailing fields such as CRCs. Before calling an encoder or advancing state, verify the complete result fits both the protocol limit and caller storage, including all required trailing bytes. Preflight capacity and arithmetic rejection must leave builder state and output bytes unchanged; cover one-byte-short, exact-capacity, and overflowing reported-length cases. Document whether an encoder callback can modify output before returning an error and require its reported length to match its writes.
- Look for existing helpers before adding protocol logic. Keep each shared algorithm or wire rule in one place, including CRC arithmetic, framing, and schema-derived offsets. Keep each caller's input rules visible, such as zeroing the outer config length for CRC while hashing LUT bytes as stored. Independent test vectors and proof expectations are intentional checks against shared mistakes.
- Make generated Rust readable too. Emit named field offsets and masks from the schema and reuse them in handwritten validators where practical. Edit the generator under `tools/od-specgen`, regenerate with `cargo xtask sync-spec`, and verify with `cargo xtask sync-spec --check`. Review the generated diff alongside the generator change.
- Make proof intent readable at the assertion. Name lengths, masks, fixture fields, and capacity bounds. Keep expected wire values independent of the production constants or logic they verify so a shared mistake cannot make the proof pass. Preserve symbolic coverage and check reachability when restructuring a harness.
- Preserve the allocation-free, dependency-free `no_std` protocol core. Prefer compile-time names and checked slices. When checking efficiency, distinguish generated source size, compiled code size, and measured runtime.

## Task history in commits

- Treat Git history as a durable record of the task tracker. For each task-related commit, include the task identifier and title, its state at that commit, the change made, verification commands and outcomes, review, and any material remaining work or limitations. Record only evidence actually obtained. For cross-cutting changes, identify the relevant tasks and their respective states.
- When implementation or reference comparison reveals a real OpenDisplay protocol defect, ambiguity, or cross-implementation inconsistency, record it in the Obsidian note `~/SyncThing/SyncThinged/Personal/OpenDisplayApp/OpenDisplay Protocol Issues.md` for upstream maintainers. Include reproducible wire evidence and a suggested protocol clarification/fix. This note tracks upstream protocol issues only; do not put bugs or omissions in this app/project there. Keep task-local implementation findings in the task card.
- Keep task notes and board status in sync with the committed work. Refer to the stable task identifier so a reader can find the task even when a commit hash changes.
- Commit messages explain changes at the commit level. Use `git log` alongside `git blame` to read the task context for a line.

## Proofs

- Keep every individual Kani proof under 30 seconds and the complete proof suite under 3 minutes (measured at `-j4` for individual harnesses; total verify time excludes initial compile). The 4 documented `od-proto::pipe_receiver::kani_proofs` exceptions at `-j4` are `proof_pipe_receiver_sr_hole_fill_drains_k2_empty_tail` (32.42 s), `proof_pipe_receiver_sr_hole_fill_drains_k2_preserved_tail` (35.89 s), `proof_pipe_receiver_sr_ooo_buffer_and_dup_preservation` (38.56 s), and `proof_pipe_receiver_sr_hole_fill_drains_k1` (44.16 s), due to `u32 % effective_window` and symbolic reorder-slot indexing inside `handle_data`; specializing `const W` in the harness alone did not fold the callee modulo and increased `-j10` contention.
- Run focused Kani harnesses for local proof changes and use `--output-format terse` (or `--output-into-files`) so CBMC's detailed property and unwind logs do not flood the session. Run the full suite only when needed, also in terse or file-backed mode; report its concise summary.  Prefer `-j10`.
- Prefer Kani inductive proofs to exhaustive tests while keeping covered surface complete.  Estabilish a base case, transition steps, and boundaries.  Being thoughtful about the structure of proofs leads to faster execution and better structure of code to be tested.
- When a Kani harness passes a frame or slice into a decoder + `copy_from_slice` and approaches the 30-second limit, specialize the slice length with `const` generics (keeping subsets, arrival orders, splits, and payload bytes symbolic), prefer `assert!(a == b)` over `assert_eq!`, and replace full-buffer loops with a universal symbolic `witness` index — symbolic slice lengths prevent CBMC from folding decoder branches and inflate `--assertion-reach-checks` / `kani::cover!` trace extraction 5–10×.

## Resource constraints

- The target for this includes resource-constrained devices.  Be careful to pack bits where appropriate and use the smallest integer type available.  Avoid floating points without explicit confirmation.

## Task hygiene

- Read task description fully.  The checkboxes may not cover everything.  When starting work on the task, not necessarily when reviewing, read the references listed in the task, understand the context, and take a moment to think and plan.  Validate that everything in the task has been accomplished.  Have any reviewers do the same.
- **Fix classes of problems, not just symptoms**: inspect every sibling parser, validator, encoder, et c. and round-trip path for the same assumption before calling a fix or audit done.  See if a different pattern or a shared helper or centralized single source of truth could have prevented the issue.
- **Suggest improvements to rules when wrapping up task**: If a rule in this file led you astray, call it up in your wrap-up summary.  If a rule would have prevented a problem you encoundered or an issue you fixed, include a suggestion in the summary.
- **Never weaken a negative test or proof**: if a behavior change makes an old negative test or proof input valid, keep or replace that negative check with a genuinely invalid input so the rejection invariant stays proved, and add a separate positive check for the newly accepted case.
- **Verify every edited proof and checkbox**: run every modified Kani harness and report its timing, and resolve every unchecked requirement or caveat in a task card before presenting it as complete.

# Embedded devices
- Aim to put what you can at the od-device layer instead of an arch-specific or board-specific crate.  We want to reuse what we can.
- When modifying feature-gated code or shared APIs used by board crates, build all Cargo feature combinations (`--no-default-features`, default, and optional diagnostic features like `--features sleep-trial`) before finishing.
- **Shared stateful scratch/decoder ownership**: Any command handler that can return an early NACK must check whether shared stateful resources (e.g., `DeviceCore::inflater`, `session_scratch`) are currently owned by an active transfer before mutating or resetting them.
- **Rollback-preserving pre-reboot hooks**: Offline flash maintenance invoked after committing a new untrusted config or OTA slot must never reclaim `inactive_sector()` before the new image/config has booted and survived its healthy window, and must await explicit `GattConnectionEvent::Disconnected` rather than a fixed delay before running blocking flash operations.

# Security
- We don't write our own crypto.  Use off-the-shelf options available to us.