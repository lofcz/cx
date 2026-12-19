# Local CX builds

Always stamp the API compatibility version before building a local CX executable outside GitHub Actions, including on winpc. An unstamped build sends `0.0.0` to the models endpoint and can lose access to models such as Astra. `CODEX_FORK_RELEASE_VERSION` and `cx --version` only identify the display release.

Follow `.github/workflows/fork-release.yml`. From the codex-plus repository root, refresh the official tags before resolving the version. Stale tags can silently select an older version.

```bash
set -euo pipefail
git fetch --no-tags https://github.com/openai/codex.git '+refs/tags/rust-v*:refs/tags/openai/rust-v*'
compat=$(python3 scripts/cx_compat_version.py | jq -er .version)
```

Sync the source to a disposable build directory on winpc first. Then stamp that copy before running Cargo. Every sync that replaces Cargo.toml or Cargo.lock requires a fresh stamp.

```bash
ssh winpc "python3 - --root ~/cx-build --stamp '$compat'" < scripts/cx_compat_version.py
```

For another build directory, run `python3 scripts/cx_compat_version.py --root "$build_root" --stamp "$compat"`. Keep the stamped Cargo files out of commits. Build with `--locked` and set the display timestamp separately.

Before switching the local launcher, verify the candidate with a fresh model catalog request. Check that the refreshed models_cache.json reports the resolved client_version and includes the requested model. Verify a live request through the installed cx and retain the prior working build for rollback.

# Collaboration tools

Astra validates the reserved `collaboration.spawn_agent` schema on every request. Preserve its schema when changing local concurrency behavior. Test the candidate against Astra before installation or release. A successful local tool invocation alone cannot detect a server-side schema rejection.
