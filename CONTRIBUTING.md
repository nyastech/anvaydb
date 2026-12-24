# Contributing

1. Run `./bolt setup` once. It installs the build tools; the first RocksDB
   build takes several minutes.
2. For a new behavior, first add its cases and limits under `verification/`.
3. Run `./bolt all` before pushing.
4. Sign off commits with `git commit -s`. Contributions are under Apache-2.0.

Use only synthetic data in tests, issues and pull requests. Changes to the paths
in `.github/sensitive-paths` need approval from a second person, except for
the maintainer's own while there is only one (decision 0006).
[verification/README.md](verification/README.md) describes merge evidence.
