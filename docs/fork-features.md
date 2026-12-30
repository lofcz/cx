# CX features

CX extends [Codex++](https://github.com/yuguorui/codex-plus).
It adapts selected features from [Codext](https://github.com/Loongphy/codext), commit `42c669b2472488f2fcd88361b15f2fac3463beb4`.
Both projects use the Apache-2.0 license. Their existing license and notices remain in this repository.

- Press **Ctrl+Shift+C** to copy the composer draft, including pending pasted text. The shortcut keeps the draft intact.
  Empty drafts do not interrupt work. Terminals that intercept the shortcut must pass it through to CX.
- Hover over a transcript or sidebar link to see its destination. **Right-click** copies the full path or URL.
  Click a file link to preview it in the sidebar. **Ctrl+click** opens a local file in its desktop default application.
- Sidebar images open fitted to the pane. Scroll the wheel or swipe vertically with two fingers to zoom around the pointer. Drag to pan.
  Horizontal scrolling and **Shift+wheel** pan sideways. **Alt+wheel** pans vertically.
  With the image pane focused, **+ / −** zoom, **WASD** pans, **0** fits the image, and **1** shows actual pixels.
  Double-click switches between fit and actual size. Modern Konsole keeps the full-color image in terminal memory while you navigate.
- Press **Ctrl+R** in the session picker to rename the selected session. Press **Enter** to save or **Esc** to cancel.
  Archived sessions remain read-only. Existing list key bindings take precedence.
- Press **Shift+Up/Down** to select prompt rows. **Shift+Left/Right/Home/End** also extends the selection.
  Selection follows wrapped rows and preserves image and paste attachments as complete elements.
  Typing, pasting, or deleting replaces the selected text.
- Press **Alt+Up/Down** to increase or decrease reasoning effort.
  Queue and question navigation uses **Ctrl+Alt+Up/Down**.
- Subagents appear below the prompt with live activity, status, elapsed time, and reported token usage.
  Press **F6**, **Down** on an empty prompt, or run `/subagents` to open their manager.
  Use the arrow keys, Page Up/Down, Home/End, or the mouse wheel to navigate; **Enter** opens the selected transcript and **x** stops a running child’s current turn.
  Click a row to select it and use **View**, **Stop**, or **Close**. Click the search field or press **/** to search.
  **Shift+F6** or the roster’s **show/hide** button collapses its rows. Parent agents retain control of child instructions.
- The bottom bar shows remaining account usage and its reset time.
  Advance usage warnings and model-switch prompts stay hidden until an actual usage limit occurs.
  The launcher disables the extra header above the prompt.
- The startup title displays **CX**. A dotted, rotating 3D CX mark appears while the prompt is empty.
  Typing pauses the animation. The reduced-motion setting also pauses it.
- `tui.server_overloaded_resume` is enabled by default. Recovery retries ten times at 10-second intervals.
  Further retries wait 20, 40, 80, 160, and 240 seconds, then stop.
  Recovery sends a queued follow-up first, or `Continue` when the queue is empty.
  **Ctrl+C**, manual submission, interruption, and session replacement cancel pending recovery.
  Manual pauses and uncertain delivery continue to block automatic submission.
- ChatGPT usage-limit failures preserve queued messages. A complete account quota refresh releases the quota hold when capacity returns.
  Empty snapshots and unrelated model quotas do not release the hold. Manual pauses remain active.

Overload recovery is enabled without a launcher override. The local launcher disables the extra status header.
You can override these settings with `-c tui.server_overloaded_resume=false` or `-c tui.status_header=true`.
Existing authentication, models, and session storage work without migration.
Codex++ workflow orchestration and provider support remain available.

## Multiple ChatGPT accounts

Your existing login is called `default`. Create another with `cx accounts add work`. Use `/accounts` inside CX for the account menu, or enter commands such as `/accounts use work` and `/accounts remove work` directly. Removing a profile signs it out and retains its local session history. Run `cx accounts` to see each account’s remaining quota, limiting window reset time, and available reset credits. Enter a name to select it, or enter `login NAME` or `logout NAME` to manage its login.

```sh
cx accounts list --json
cx accounts use auto
cx accounts current
cx --account work exec "Run the next job"
cx --account work --export-auth | ssh worker cx --account work --import-auth
```

`--export-auth` writes the selected ChatGPT OAuth credentials to stdout. Treat the output like a password. `--import-auth` reads the document from stdin and replaces that profile’s saved login. For devices that run continuously in parallel, sign in separately on each device so each installation can refresh its own login.

In `auto` mode, each new local session or job selects the available account with the most remaining quota across its limiting windows. Account quota checks can be reused for 30 seconds. A running job keeps its account, including during retries and reset claims. The local usage footer and reset confirmation identify the selected profile. All profiles share one `CODEX_HOME`: configuration, sessions, history and resume/fork work the same whichever account runs them, so `auto` can resume a session started on another account. Only each profile's login and quota cache live apart under `CODEX_HOME/cx-accounts/profile-NAME`; `default` uses the login in `CODEX_HOME` itself. Commands that never call the model (`mcp`, `doctor`, `archive`, …) skip the quota check in `auto` and run as `default`.

## Profiles

A profile is a `CODEX_HOME/NAME.config.toml` file that `cx --profile NAME` (or `-p NAME`) layers over `config.toml`. Run `cx profiles` in a terminal to browse, create, copy, edit, rename and delete profiles interactively. Every action also works from scripts:

```sh
cx profiles list --json
cx profiles show fast
cx profiles create fast --from base --model vendor/model --effort low
cx profiles edit fast --set model_providers.example.stream_idle_timeout_ms=600000 --unset model_context_window
cx profiles edit fast --rename faster
cx profiles edit faster --editor
cx profiles delete faster --yes
```

`create` and `edit` prompt for the common settings when a terminal gets no options. Outside a terminal they never prompt, and `delete` requires `--yes`. A change that cx could not load is rejected before anything is saved. Comments and layout survive edits, except in `show`, which prints a normalized copy with secret values redacted. A warning appears when the provider is undefined or the selected model has no entry in the profile's model catalog.

## Local launcher

`scripts/install/cx-local.sh` launches the separately installed local package.
It uses an embedded server for local sessions.
An explicit `--remote` connection keeps its requested server.
The launcher uses existing Codex configuration, authentication, and history.

Install the launcher as `~/.local/bin/cx`, with `~/.local/bin` on your PATH.
Place the package entrypoint link at `${XDG_DATA_HOME:-$HOME/.local/share}/codex-plus/bin/cx-binary`.
The package retains its internal `bin/codex++` entrypoint for updater compatibility.
The launcher directs binary updates to this separate installation directory.
Source builds do not require a published GitHub release.

The command works in interactive shells and scripts.
It leaves the system C compiler, `cc`, available to builds.
When upgrading from CC, remove the previous `~/.config/fish/functions/cc.fish` function.
Run `functions --erase cc` in existing Fish sessions to unload the previous function.

## Validate changes

Run these commands from `codex-rs`:

```sh
export RUST_MIN_STACK=16777216
cargo fmt --all --check
cargo test --locked -p codex-tui --lib cc_
cargo test --locked -p codex-tui --lib codext_
cargo test --locked -p codex-tui --lib resume_picker
cargo test --locked -p codex-workflow -p codex-workflow-extension
```

The fork's broader checks remain in `.github/scripts/fork-key-tests.sh`.

## Update from Codex++

The `CX daily sync` workflow runs at 04:17 UTC each day.
It rebases the CX commits onto `yuguorui/codex-plus`, using the recorded parent commit.
DeepSeek V4.1 Flash 1017 resolves conflicts through Vercel AI Gateway.
The `CX_AI_GATEWAY_KEY` repository secret supplies its key.
The `CX_SYNC_SSH_KEY` secret holds a deploy key scoped to this repository.
Only the final push step receives that key, after validation passes.
Set the `CX_SYNC_MODEL` repository variable to select another Gateway model.
The local `.env` file can hold the same key; Git ignores that file.

The workflow audits every fork commit and runs `.github/scripts/fork-key-tests.sh` before updating `main`.
A failed rebase or validation leaves `main` and the last published binaries unchanged.
Successful syncs trigger `fork-release.yml` for Linux x64, Apple Silicon macOS, and Windows x64.
Release publication requires successful builds, regression checks, and installer checks.

The CursorPlusPlus `Publish CX binaries to Hetzner` workflow checks for releases hourly at minute 43.
It uses that repository's existing SSH secrets and verifies uploaded checksums.
It publishes release directories before replacing the latest-version manifest.
The server keeps seven releases under `https://cx.lofcz.dev/releases/`.

Install or migrate a local source build with:

```sh
curl -fsSL https://cx.lofcz.dev/install.sh | bash
```

Then run `cx update` whenever you want the latest published package.
It preserves Codex configuration, authentication, and sessions.
The native updater and update notice use the Hetzner channel.
GitHub Releases retain the original build artifacts and source commit.

Windows uses `irm https://cx.lofcz.dev/install.ps1 | iex` and exposes the same `cx` command.
Uninstall with `curl -fsSL https://cx.lofcz.dev/uninstall.sh | bash` on Linux or macOS.
On Windows, use `irm https://cx.lofcz.dev/uninstall.ps1 | iex`.
Both commands keep existing Codex configuration, authentication, and sessions.

### Manual source sync

The parent rewrites its history during daily rebases. Use the pinned parent commit in `.codex-plus-base`.
Commit local changes before you update. Create an update branch, then run:

```sh
git fetch upstream main
git switch -c update/codex-plus
git rebase --onto upstream/main "$(cat .codex-plus-base)"
git rev-parse upstream/main > .codex-plus-base
git add .codex-plus-base
git commit -m 'chore: update Codex++ base'
```

Resolve conflicts and run the fork checks before updating the main branch with `--force-with-lease`.
The inherited automatic rebase runs only in the parent repository.
CX uses its separate daily workflow and Gateway secret.

## Voice dictation

Hold **Alt+W** in the composer to record from the default microphone. Release **W** to transcribe, or press **Enter** if your terminal does not report key releases. **Esc** discards a recording. The final text goes at the cursor and remains editable before sending.

Open `/voice` to change the Soniox model. The same setting in `config.toml` is:

```toml
[tui]
dictation_model = "stt-async-v6"
```

Set `SONIOX_API_KEY` or store the key in `soniox.key` in your Codex home (normally `~/.codex`, with file mode 0600 on Unix). The key needs Soniox file and async transcription access. CX sends the completed recording on release and requests deletion of the uploaded file and transcription after processing.

Linux can record with `parec` or `arecord`. macOS supports SoX or FFmpeg. Windows uses SoX. F8 controls the separate realtime voice call.
