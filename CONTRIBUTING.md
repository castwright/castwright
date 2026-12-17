# Contributing to Castwright

Castwright is pre-1.0 and in use on a real stream. The most useful things right now are bug reports from real rigs — what you ran, on what hardware, and what broke — and fixes for them. Measurements, prior art and "I tried this and it broke" on the [`spike` issues](https://github.com/castwright/castwright/issues?q=label%3Aspike) still help too.

## Ground rules

- **Issue first.** Open or pick an issue before starting work, and reference it in the PR (`Closes #N`).
- **The stream stays up.** A change that lets one source, destination or plugin take down program output is a bug, however good the feature is.
- **Talk before you build something big.** A new source, destination or platform starts as an issue, so the scope gets settled before the code.

## Commits

Every commit needs two things. CI checks both on every PR.

**A DCO sign-off.** By signing off you certify the [Developer Certificate of Origin](https://developercertificate.org/) — that you wrote the change, or have the right to submit it under the project's license. There's no CLA.

```bash
git commit -s -m "fix(audio): hold sync across device replug"
```

Forgot? `git rebase --signoff main` fixes a whole branch.

**A [Conventional Commits](https://www.conventionalcommits.org/) subject.** Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`. Scope is optional but preferred. Releases are cut by release-please from these subjects — `feat` and `fix` show up in the changelog, so write them for a reader.

Keep commits to a single line. Context goes in the PR description.

## Docs

The docs site is `docs/` built with MkDocs Material (`mkdocs.yml`), published to GitHub Pages from `main`. A change that alters what a user does or sees updates its page in the same PR. A new page goes in the `nav:` of `mkdocs.yml`, or the strict build fails. Preview it:

```bash
pip install -r docs/requirements.txt
mkdocs serve
```

## Branches and PRs

- Branch names: `<type>/<short-slug>` — `feat/srt-input`, `fix/mixer-drift`, `spike/r12-mevo-hevc-srt`.
- PR titles follow the same Conventional Commits format.
- PRs merge with a merge commit. No squash, no rebase.
- Don't merge `main` into a PR branch just to keep it current. Merge it in only for a conflict, or when a throwaway local merge shows the two don't build or test together.
- If `main` was merged in, check before merging that release-please can still see the PR's commits. A commit dated before the last release can drop out of the next changelog. Add a `BEGIN_COMMIT_OVERRIDE` block to the PR body only for the commits it can't see.
- Runtime changes need a test plan in the PR: which rig or OS, what you ran, what you saw. If it touches sources, destinations or devices, include a failure-injection step — kill it, unplug it, drop the network.

## License

Contributions are licensed under [AGPL-3.0-or-later](LICENSE) with the [NDI additional permission](LICENSE-NDI-EXCEPTION.md). The [plugin API spec](docs/plugin-api.md) and its [JSON Schemas](schemas/plugin/v1/) are MIT OR Apache-2.0, and so will the plugin SDK be.
