# Contributing to Castwright

Castwright is pre-alpha — Phase 0 is research spikes, not features. The best contributions right now are findings on the [`spike` issues](https://github.com/castwright/castwright/issues?q=label%3Aspike): measurements, prior art, "I tried this and it broke."

## Ground rules

- **Issue first.** Open or pick an issue before starting work, and reference it in the PR (`Closes #N`).
- **The stream stays up.** A change that lets one source, destination or plugin take down program output is a bug, however good the feature is.
- **No code without a plan.** Until Phase 0 exits, code lands as spikes, not engine features.

## Commits

Every commit needs two things. CI checks both on every PR.

**A DCO sign-off.** By signing off you certify the [Developer Certificate of Origin](https://developercertificate.org/) — that you wrote the change, or have the right to submit it under the project's license. There's no CLA.

```bash
git commit -s -m "fix(audio): hold sync across device replug"
```

Forgot? `git rebase --signoff main` fixes a whole branch.

**A [Conventional Commits](https://www.conventionalcommits.org/) subject.** Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`. Scope is optional but preferred. Releases are cut by release-please from these subjects — `feat` and `fix` show up in the changelog, so write them for a reader.

Keep commits to a single line. Context goes in the PR description.

## Branches and PRs

- Branch names: `<type>/<short-slug>` — `feat/srt-input`, `fix/mixer-drift`, `spike/r12-mevo-hevc-srt`.
- PR titles follow the same Conventional Commits format.
- PRs merge with a merge commit. No squash, no rebase.
- Runtime changes need a test plan in the PR: which rig or OS, what you ran, what you saw. If it touches sources, destinations or devices, include a failure-injection step — kill it, unplug it, drop the network.

## License

Contributions are licensed under [AGPL-3.0-or-later](LICENSE) with the [NDI additional permission](LICENSE-NDI-EXCEPTION.md). The plugin SDK, once it exists, is MIT OR Apache-2.0.
