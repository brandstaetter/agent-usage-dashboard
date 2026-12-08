# Security and usability review

Reviewed: 2026-12-08, at commit `b33fee5` (v0.2.1), on macOS.

## Summary

The codebase is in good shape. The privacy boundary described in `docs/credential-safety.md` is largely what the code implements: no shell, bounded inputs, permit-listed fields, sanitized errors, parameterized SQL, and no listening socket.

The review found no critical issue. The most important items are:

- **Security:** the database and config are created world-readable, which contradicts `docs/architecture.md`; and the Mistral Vibe app server is started in the shared temp directory.
- **Usability:** `Ctrl+C` does not quit the dashboard; the global `--codex-executable` is ignored by `refresh codex` and `watch codex`; and a malformed config blocks every command, including the `config show` the README recommends for diagnosing it.

### What was checked

| Check | Result |
| --- | --- |
| Manual read of all non-test sources (`src/**`, about 6,000 lines), CI workflows, README and `docs/credential-safety.md` | Done |
| `cargo clippy --all-targets --locked -- -D warnings` | Clean |
| `cargo test --locked` | 211 passed, 0 failed |
| File permissions of the live data directory on this machine | Checked (see S1) |
| Copilot SDK build script (runtime download) | Downloads from GitHub releases and verifies SHA-256 |
| `cargo audit` 0.23.0 and `cargo deny check advisories` 0.22.3 (run after the initial review) | 10 advisories in 3 crates; 6 remain after lockfile updates, all in build-time `zip` (see S9) |
| Running the TUI interactively, Windows and Linux behaviour | **Not tested**: findings there come from reading the code |

### Status after the fixes

Every finding has been addressed on the `review-fixes` branch. The findings below keep their original text as the record of what was found; this table records what was done.

| Finding | What changed |
| --- | --- |
| S1 | Directories are created 0700; the database, its `-wal`/`-shm` files and the settings file are set to 0600 on every open (Unix). Existing directories are not changed. |
| S2 | The Vibe app server runs in `<data-dir>/vibe-workdir` (0700), not the temp directory. |
| S3 | Codex and Vibe programs are resolved to an absolute path once per process. `doctor` prints the resolved path; `refresh` output does not. |
| S4 | The relay keeps at most 1 MiB per output stream and stops the formatter after 30 seconds. |
| S5 | Actions pinned to commit SHAs, `--locked` everywhere, a `cargo deny` job (also weekly), and build-provenance attestation on release. **The workflows have not run on GitHub yet.** |
| S6 | An ASCII allow-list is applied to Copilot quota keys at the provider boundary. It was not moved into the domain layer, to avoid rejecting rows already stored. |
| S7 | History queries use fixed SQL with a bound limit. |
| S8 | Documentation corrected; `Cargo.toml` repository URL fixed. |
| S9 | Lockfile updates plus the Copilot SDK upgrade; no known vulnerabilities remain. |
| U1, U2, U9 | Fixed in the first round. |
| U3 | Errors name the file, line and (for unknown, missing or duplicate keys) the key. Saves are atomic. `config path` and `config reset` work with a broken file. **Not done:** `ingest`/`relay` do not fall back to defaults, because default retention could prune history the user chose to keep; they record a `config` health class instead. |
| U4 | A failed quota call checks Copilot's sign-in state and reports `not_authenticated`. `not_entitled` cannot be told apart by the SDK and is documented as not produced. *The signed-out path was not exercised against a real signed-out CLI.* |
| U5 | Columns adapt down to about 50 columns, the status header wraps, panels are sized by row count, hidden rows are announced, and a minimum-size hint is shown. |
| U6 | New `doctor` and `status` commands with a next step per error class; `?` help overlay and `r` refresh in the dashboard. The dashboard header still shows the class name only. |
| U7 | Claude ingest and relay record health, including `config`. |
| U8 | Quitting waits at most 5 seconds, then detaches unfinished workers. The child process is not killed. |
| U10 | A straight-line "full in ~X" estimate in the dashboard and in `status`; `history --provider` and `--json`; `status --json`. No sparkline. |
| U11 | Empty state names Vibe; the latest alert shows its age; `watch vibe` added; `NO_COLOR` honoured; Windows `PATHEXT` lookup reused for Codex and Vibe (*unverified on Windows*). |

Checks after the fixes: `cargo clippy --all-targets --locked -- -D warnings` clean, `cargo test --locked` 245 passed, `cargo audit` 0 vulnerabilities, `cargo deny check` ok. Live checks on macOS: `refresh vibe`, `refresh copilot`, `doctor`, `status`, `history --json`. The interactive dashboard, Windows and Linux remain untested.

Severity reflects a single-user developer machine. Items marked *unverified* are reasoned from code and need a test on the named platform.

## Security findings

### S1. Database and config are world-readable (Medium) — fixed

`Storage::open_with_busy_timeout` ([storage.rs:36](../src/storage.rs)) and `AppConfig::save` ([config.rs:229](../src/config.rs)) use `fs::create_dir_all` and `fs::write` with default permissions. On this machine the result is:

```text
drwxr-xr-x  dev.agent-tools.agent-usage-dashboard/
-rw-r--r--  config.toml
-rw-r--r--  usage.sqlite3
```

`docs/architecture.md:444` states "Create app directories/files with user-only permissions where supported", so the code does not match the design. Any local account or process can read usage patterns, timestamps and provider health.

**Recommendation:** on Unix, create the directories with mode `0700` (`DirBuilderExt::mode`) and the database and config with `0600`. SQLite gives the `-wal` and `-shm` files the same mode as the main file. For existing installs, tighten the mode on open if the file is owned by the current user. On Windows the per-user profile ACL is normally sufficient; document that.

### S2. Vibe app server runs in the shared temp directory (Medium on multi-user Linux, Low elsewhere) — fixed

`VibeAccountAdapter::read_budget` ([vibe_account.rs:104](../src/providers/vibe_account.rs)) uses `std::env::temp_dir()` both as the child's working directory and as `agentConfig.cwd`. The comment says this keeps project-level Vibe configuration out of the read.

On Linux `temp_dir()` is usually `/tmp`, which every local user can write to. Another user could place a `.vibe/` directory or other project files there, and the app server would then treat `/tmp` as its project every 5 minutes. Whether Vibe loads project config from an untrusted directory was not verified. On macOS `$TMPDIR` is per-user, so the exposure is small.

**Recommendation:** use a dedicated empty directory the dashboard owns, for example `<data-dir>/vibe-workdir` with mode `0700`.

### S3. Executables are resolved through `PATH` on every poll (Low) — fixed

`codex`, `vibe-app-server` and relay commands are looked up by bare name each time they are spawned (every 60 seconds for Codex). This is documented as a residual risk. A later `PATH` change silently changes which binary runs with the user's provider credentials.

**Recommendation:** resolve each program to an absolute path once at startup and reuse it for the life of the process. Print the resolved path in `refresh` output and in a diagnostic command (see U6), so the user can see what is being trusted.

### S4. Relay buffers formatter output without a limit or timeout (Low) — fixed

`run_process` ([status_line_relay.rs:115](../src/status_line_relay.rs)) reads the wrapped command's stdout and stderr fully into memory and waits for it to exit with no deadline. A hung formatter hangs the status line on every refresh; a runaway one grows memory without bound. The input side is bounded correctly.

**Recommendation:** cap each stream (1 MiB is ample for a status line) or stream it straight through, and kill the child after a few seconds.

### S5. CI and release supply chain (Low) — fixed

- Actions are pinned to mutable tags (`actions/checkout@v4`, `dtolnay/rust-toolchain@stable`). The release job holds `contents: write`.
- No advisory scan runs in CI, although the commit history shows advisories being patched by hand.
- `ci.yml` builds without `--locked`; only `release.yml` uses it.
- Releases publish `SHA256SUMS` next to the archives. That detects corruption, not tampering.

**Recommendation:** pin actions to commit SHAs, add a `cargo audit` or `cargo deny` job (also on a weekly schedule), use `--locked` everywhere, and add `actions/attest-build-provenance` to the release job.

### S6. Scope keys allow non-ASCII format characters (Low) — fixed, with a noted difference

`validate_text` ([domain.rs:271](../src/domain.rs)) rejects `char::is_control`, which stops ANSI escape injection into `history` output and notifications. It does not reject Unicode format characters such as bidirectional overrides or zero-width characters. Codex, Antigravity and Vibe keys go through an ASCII allow-list first; Copilot quota keys are passed through as received ([github_copilot.rs:276](../src/providers/github_copilot.rs)).

**Recommendation:** enforce one ASCII allow-list (`[A-Za-z0-9._-]`) in the domain layer for every provider.

### S7. SQL text built with `format!` (Informational) — fixed

`query_history` ([storage.rs:204](../src/storage.rs)) interpolates `filter` and `limit` into the statement. Both are internal constants or a validated integer today, so this is not exploitable. Binding `limit` as a parameter would keep it that way if the function gains callers.

### S8. Documentation drift (Informational) — fixed

- `docs/credential-safety.md` says the dashboard "does not query Vibe's billing-derived usage gauge" in the hook section, directly after the section describing that it does (through `account/read`).
- The data-removal steps in the same file omit the Vibe hook.
- "No direct provider HTTP client" is true of the dashboard's own code, but the binary links `reqwest` through `github-copilot-sdk`. Saying so avoids surprises for anyone auditing the binary.
- `Cargo.toml` pins `github-copilot-sdk = "=1.0.14"`, while `docs/architecture.md` and the stored `source_version` string ([github_copilot.rs:336](../src/providers/github_copilot.rs)) say `1.0.13`.
- `Cargo.toml` `repository` points to `agent-user-dashboard`; the remote is `agent-usage-dashboard`.

### S9. Known advisories in locked dependencies (Medium) — fixed

**Update 2:** `github-copilot-sdk` was moved from 1.0.14 to 1.0.35, which builds with `zip` 9.9.0. `cargo audit` now reports no vulnerabilities; only the three unmaintained-crate warnings remain. `refresh copilot` was checked against a live account after the upgrade.

**Update 1:** `serde_json` (1.0.157), `url` (2.5.9, with `form_urlencoded` 1.2.3) and `pin-project-lite` (0.2.19) were updated in `Cargo.lock`. A rerun of `cargo audit` reports only the six build-time `zip` advisories and the three unmaintained-crate warnings, which need upstream releases. The table below records the state before the update.

`cargo audit` against `Cargo.lock` reports 10 vulnerabilities and 4 warnings:

| Crate (locked) | Advisories | How it is used | Fix |
| --- | --- | --- | --- |
| `serde_json` 1.0.151 | RUSTSEC-2026-0650 (stack overflow parsing `Value` from untrusted input), -0649 (`RawValue` from a map skips validation), -0659 | Direct dependency. The Claude and Codex parsers build a `Value` from external input, and the Vibe adapter uses `RawValue`, so the first two apply to this code. | `cargo update -p serde_json` (>= 1.0.157) |
| `url` 2.5.8 | RUSTSEC-2026-0592 (stack overflow in `Url::origin()`) | Transitive, through `reqwest` in `github-copilot-sdk` | `cargo update -p url` (>= 2.5.9) |
| `zip` 2.4.2 | RUSTSEC-2026-0367, -0368, -0369 (CVSS 9.1), -0429, -0545, -0548 | Build dependency of `github-copilot-sdk` only: it unpacks the SHA-256-verified Copilot runtime at build time and is not linked into the shipped binary. Practical risk is low. | Needs an SDK release that depends on `zip` >= 9.0.5 |

Warnings: `pin-project-lite` 0.2.17 is yanked (`cargo update -p pin-project-lite`); `zbus_names`, `zvariant` and `zvariant_derive` are unmaintained (Linux only, through `notify-rust`; no fixed version exists).

Whether these advisories are reachable in practice was not tested. The `serde_json` and `url` fixes are lockfile-only updates.

### Confirmed good

- All children are spawned with an argument vector; nothing passes through a shell.
- Every external input is size-bounded (1 MiB documents, 256 KiB protocol lines, capped message counts) and has a deadline.
- Error types carry a class only; provider output and deserializer messages never reach logs, storage or the terminal.
- Config uses `deny_unknown_fields` and range validation; it has no field for paths or credentials.
- All data-carrying SQL uses bound parameters; schema migrations run in transactions with a row-count check.
- Child stderr is drained and discarded.

## Usability findings

U1, U2 and U9 were fixed after this review; their descriptions below record the behaviour at `b33fee5`.

### U1. `Ctrl+C` does not quit the dashboard (High) — fixed

The TUI runs in raw mode, where `Ctrl+C` arrives as a key event instead of a signal. `handle_event` ([tui.rs:588](../src/tui.rs)) handles only `q` and `Esc`, so the most common way to stop a terminal program does nothing.

**Recommendation:** treat `Ctrl+C` (and `Ctrl+D`) as quit.

### U2. Global `--codex-executable` is ignored by `refresh codex` and `watch codex` (High) — fixed

Both subcommands have their own `--executable` defaulting to `codex` ([cli.rs:195](../src/cli.rs), [cli.rs:209](../src/cli.rs)) and never read the global option. The README troubleshooting entry suggests `refresh codex` and `--codex-executable` together, which silently uses the wrong binary.

**Recommendation:** make the subcommand option optional and fall back to the global value, or remove the duplicate.

### U3. A malformed config blocks everything, with no detail (High) — fixed, with a noted difference

`run` loads the config before dispatching any command ([cli.rs:324](../src/cli.rs)). If the file is malformed, `config show` fails too, yet the README says to "compare the file with `config show` output". The parse error is discarded ([config.rs:224](../src/config.rs)), so the user is not told which key or line is wrong. Status-line ingestion fails on every invocation until the file is fixed.

Saving is also not atomic (`fs::write`). The TUI rewrites the file on each provider-management keypress while hooks read it, and a crash mid-write leaves a truncated file.

**Recommendation:**

- Include the TOML error's line and key in the message; it is the user's own settings file and holds no secrets.
- Let `config show` and a new `config path` work without a valid file, and add `config reset`.
- Write to a temporary file and rename it into place.
- For `ingest` and `relay`, fall back to defaults with a warning instead of dropping data.

### U4. Copilot never reports "not authenticated" (Medium) — fixed

`CopilotError::NotAuthenticated` and `NotEntitled` exist and the README lists them as health classes, but `map_start_error` and `map_rpc_error` ([github_copilot.rs:343](../src/providers/github_copilot.rs)) never produce them. A logged-out user sees `Copilot rpc ×12`.

**Recommendation:** map the SDK's authentication and entitlement errors to these variants, or remove them from the code and the README.

### U5. Layout needs about 134 columns and has no scrolling (Medium) — fixed

The provider table uses fixed widths of 8 + 24 + 43 + 20 + 8 + 24 plus spacing and borders ([tui.rs:557](../src/tui.rs)). On a standard 80 or 100 column terminal the Reset, Age and State columns are cut off. The header status line is a single row holding five providers and is truncated the same way. Five panels share the height equally and rows that do not fit are dropped silently.

**Recommendation:** choose columns by available width (drop Age and State first, shorten the bar), wrap the status header to two lines, size panels by their row count, and show a "terminal too small" hint below a minimum size.

### U6. Failures are shown as bare class names with no next step (Medium) — fixed

The header shows text such as `Codex spawn ×12`. The meaning and the fix are only in the README. There is no in-app help, and no single command that checks a setup.

**Recommendation:**

- Add a `doctor` (or `status`) command that reports, per provider: resolved executable path, last success, last error class with a one-line fix, plus the active config and data paths.
- Add a `?` help overlay in the TUI and show a one-line hint for the selected provider's error.
- Add an `r` key to refresh now instead of waiting for the interval.

### U7. Claude ingestion failures are invisible (Medium) — fixed

Antigravity and Vibe ingestion record attempts and failures in `provider_state`; Claude ingestion and relay do not ([cli.rs:560](../src/cli.rs), [cli.rs:577](../src/cli.rs)). `relay_context` also swallows config and database errors ([cli.rs:455](../src/cli.rs)). A broken Claude integration therefore shows only as `Claude seen 3h ago`, which looks the same as Claude being idle.

**Recommendation:** record health for Claude the same way as the other push providers, including a `config` class when the relay cannot load its context.

### U8. Quitting can hang for up to a minute (Medium) — fixed, with a noted difference

`stop_and_join` ([cli.rs:483](../src/cli.rs)) waits for any in-flight probe. A probe can take up to 20 seconds for Codex, 30 for Copilot and about 90 for Vibe. The terminal is already restored, so the shell simply appears frozen.

**Recommendation:** kill the child process when the stop signal is set, or detach workers on exit.

### U9. A failed preference save closes the dashboard (Low) — fixed

`persist_provider_preferences` propagates its error with `?` ([tui_runtime.rs:49](../src/tui_runtime.rs)). With a read-only or malformed config file, pressing `v` or `[` ends the session.

**Recommendation:** keep running and show the failure in the footer.

### U10. Stored history is not used in the dashboard (Low) — fixed, with a noted difference

Thirty days of snapshots are kept, but the TUI shows only the latest value and the `history` command prints a flat list with no filter.

**Recommendation:** add a sparkline or burn-rate estimate per window ("at this rate, exhausted in 2h 10m"), which is the question a quota dashboard is usually opened to answer. Add `history --provider` and `--json`, and a `status --json` one-shot for scripts and status bars.

### U11. Smaller items (Low) — fixed

- The empty-state message names Codex, Copilot, Claude and Antigravity but not Vibe ([tui.rs:425](../src/tui.rs)).
- "Latest alert" shows the alert kind without its age or value.
- There is no `watch vibe`, although `refresh vibe` exists.
- Usage colour uses an RGB orange and there is no `NO_COLOR` support. The stale state does have a text marker, which is good.
- *Unverified, Windows:* Codex and Vibe are spawned with `Command::new("codex")`, which finds `.exe` files only. An npm-installed `codex.cmd` shim would fail with `spawn`. The relay already has a `PATHEXT` resolver ([status_line_relay.rs:198](../src/status_line_relay.rs)) that could be reused.

## Suggested order of work

All seven steps originally listed here are done; see "Status after the fixes" above. What is left:

1. Open the dashboard once at 80 and 50 columns and try `r`, `?` and `Ctrl+C`: the layout changes were tested through rendering tests only.
2. Push the branch and confirm the pinned actions, the `cargo deny` job and (on the next tag) the attestation step run.
3. Test on Windows and Linux, in particular program lookup and file modes.
4. Sign out of Copilot CLI once and confirm the health class reads `not_authenticated`.
