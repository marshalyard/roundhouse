# roundhouse

Runs functions on any runtime, starting with WebAssembly. Its design is at
<https://marshalyard.github.io/docs/design/functions.html>.

**Before you edit any file, however small the change, invoke the `marshalyard:change-code` skill.**
If you do not have it, follow the rules below.

## Checks

Run these before every commit:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
POINTSMAN=<path of its binary> cargo test --test pointsman -- --ignored
```

The last one delivers events with the real pointsman. CI runs it with a release.
`tests/turntable.sh` runs a container with the real turntable. It needs Linux and Docker 28, so CI runs it.

## Rules

- `main` changes only through a pull request. A person approves every merge.
- Each change also has a pull request in `marshalyard/docs` that adds an entry to
  `src/changes/roundhouse.md`. The two link to each other; the docs one is merged second.
- `README.md` and `docs/` change in the same pull request as the code they describe.
- The pull request title starts with its kind: `feat:`, `fix:`, `docs:` or `chore:`. It sets the
  version, and merging releases it.
- A change in behaviour comes with a test.
- Stay in scope: "Not goals" in the design. Ask before adding a dependency.
- No AI attribution lines in commits or pull requests.

## Working

- One task per session. Write decisions into the documents, not only the conversation.
- Search before reading whole files.
