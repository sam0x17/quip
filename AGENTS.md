# Repository rules

- Release only when the owner says a version is ready. Without that go-ahead,
  do not bump the version, publish to crates.io, push a release tag or create
  a GitHub release.
- Mirror every crates.io release with a GitHub release: the same version, the
  tag `vX.Y.Z` on the published commit, and that version's notes from
  `CHANGELOG.md`. Mark it as a pre-release until 1.0.
- All crates share one version and are released together. Follow
  [docs/releasing.md](docs/releasing.md) step by step.
- [docs/development.md](docs/development.md) lists the toolchains and the
  checks CI runs. Run them before committing.
- Batch several ready features and fixes into one integration candidate by
  default. Hosted CI takes about 50 minutes per push. Run focused checks
  locally while developing and avoid pushing each change just to start CI.
- Review the combined diff and run the required checks on the exact commit
  that will land. Merge, deploy and verify the batch together. Work on the
  next batch separately while CI runs. Split out an urgent fix or work that
  needs independent rollout or rollback, and record why.
- Never print, copy or commit a crates.io token or anything else from
  `~/.cargo/credentials.toml`.
