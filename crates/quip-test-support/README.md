# quip-test-support

Fake servers, failure injection and shared fixtures for Quip's own tests.

This package is never published and is never a normal dependency of a product
crate. A crate that uses it declares a path-only development dependency, which
Cargo strips when it packages that crate:

```toml
[dev-dependencies]
quip-test-support = { path = "../quip-test-support" }
```

CI rejects any other kind of dependency on this package, and the package
rehearsal leaves it out. The base features depend on no Quip crate other than
`quip-types`, so the terminal client can use them without reaching the store,
agent, model or tool crates.

Base modules:

- `bounded`: a ten-second bound for fixture waits and an `eventually` poll.
- `dirs`: private `/tmp` state, config and working directories that refuse to
  resolve inside the developer's home or a live Quip installation.

Part of the [Quip workspace](https://github.com/sam0x17/quip). See the
[development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md)
for how the fixtures are used. Publication is disabled.
