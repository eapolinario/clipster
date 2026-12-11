---
name: cut-release
description: Cut a Clipster release. Use when the user asks to release, tag, ship, or publish a new version of Clipster, bump the version, or push a v* tag. Wraps release.ps1, adds commit trailers, pushes, and checks the release workflow.
---

# Cut a Clipster release

Clipster releases are driven by `release.ps1` at the repo root. Pushing a `v*`
tag runs `.github/workflows/release.yml`, which builds x64 and arm64 NSIS
installers and publishes them to a GitHub Release. Do not push a tag until the
user confirms the version.

## Steps

1. **Check the tree.** Run `git status --short --branch`. Stop if there are
   uncommitted changes or the branch is not `main` up to date with `origin/main`.

2. **Review unreleased work.** Run `git log --oneline <last-tag>..HEAD`, where
   `<last-tag>` is `git describe --tags --abbrev=0`. Summarize the commits for
   the user.

3. **Pick the version.** Use semver without a `v` prefix.
   - Patch (`0.4.2`): fixes only.
   - Minor (`0.5.0`): any new feature.
   - Ask the user to confirm with `ask_user`. Recommend the bump type.

4. **Run the release script.**
   ```powershell
   .\release.ps1 -Version <x.y.z>
   ```
   It updates `src-tauri\Cargo.toml` and `src-tauri\Cargo.lock` as needed and commits
   `chore: bump version to <x.y.z>` only when those files change; it creates
   annotated tag `v<x.y.z>`. It does
   not push. It fails if the tag already exists.

5. **Add commit trailers.** The script does not add the repo trailers. If the
   script created a version-bump commit, amend it with the trailers below, then
   re-create the tag on the new commit; otherwise keep the existing commit and
   tag. Nothing has been pushed yet.
   ```powershell
   git tag -d v<x.y.z>
   git commit --amend -m "chore: bump version to <x.y.z>" -m "Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>" -m "Copilot-Session: <session-id>"
   git tag -a v<x.y.z> -m "Clipster v<x.y.z>"
   ```
   Omit the `Copilot-Session` line if no session ID is available.

6. **Confirm before pushing.** Show the user `git log -1` and `git show v<x.y.z> --no-patch`.
   Push only after the user confirms.
   ```powershell
   git push origin main
   git push origin v<x.y.z>
   ```

7. **Watch the workflow.** Run `gh run list --repo eapolinario/clipster --workflow release.yml --limit 3`,
   then `gh run watch <run-id> --repo eapolinario/clipster --exit-status`.
   Confirm the release exists with `gh release view v<x.y.z> --repo eapolinario/clipster`.

## Dry run

To build installers without a release, run the `release` workflow from the
Actions tab with `workflow_dispatch`, or run `gh workflow run release.yml --repo eapolinario/clipster`.
The publish job runs only for tag pushes.

## Troubleshooting

- **"Tag already exists"**: pick a new version, or delete the local tag only if it was never pushed.
- **Workflow fails at "Verify tag matches Cargo.toml version"**: the tag points to a commit where `Cargo.toml` has a different version. Re-run the script on a corrected commit.
