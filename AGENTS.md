# srcmap agent guide

## Start here

- `CONTRIBUTING.md` has the setup, the project structure and the hooks.
- A change is complete when `corepack pnpm run check` and `corepack pnpm test`
  pass. Run `corepack pnpm run build:test-artifacts` before the JavaScript
  tests.
- Use conventional commit prefixes.

## Write for the reader

Write code comments, docs, commit messages, PR text, and changelog entries
for a reader who did not see the session. Do not put the conversation, the
prompt, discarded attempts, or the edit history into them. Describe the code
as it is now. For a regression, state what breaks without the code, and link
the issue. `scripts/check-comment-quality.mjs` blocks narration and history
comments in the hk pre-commit hook, the CI "JS Hygiene" job, and Claude edits.

## Testing policy

Separate fix proof from permanent CI tests. Record fix proof in the pull
request test plan with a repro command, fixture run, or before/after output.
Delete temporary proof tests before you commit unless they clear the keep bar.
`Tests kept: none` is valid for a narrow fix when existing tests protect the
surrounding contract.

Commit a new permanent test (or table row) only when both conditions hold:

1. The test catches a realistic regression that the compiler, Clippy, type
   checks, and existing tests miss.
2. Normal users would hit the bug, or the test guards a high-consequence area:
   - VLQ and ECMA-426 source map and scopes spec compliance;
   - parsing, encoding, remapping, concatenation, and symbolication correctness;
   - UTF-16 and UTF-8 column conversion and boundary edge cases;
   - malformed-input, overflow, recursion, and panic safety;
   - CLI security boundaries in `fetch` and `sources --extract`;
   - public Rust, JS, WASM, NAPI, and CLI API contracts;
   - workflow and repository policy gates.

Do not add permanent tests for these categories:

- compiler, derive, or plain serde guarantees (`Clone`, `Debug`, `PartialEq`),
  or `typeof` checks for exports already exercised by behavioral tests;
- trivial getters or smoke runs without behavioral assertions;
- cosmetic prose wording or rare edge cases with harmless fallback behavior;
- wall-clock sleep timers or oversized fixture loops when a deterministic
  check or smaller boundary input catches the same defect;
- redundant sibling twins that execute the same branch as a surviving test.

Test at the lowest layer that catches the regression. Do not add a CLI
subprocess test when a unit test in the owning crate covers the branch. Keep
one representative CLI integration test per command contract, flag surface,
or exit code. Before you add a test, search for an existing test that covers
the behavior and extend it. Never lower coverage or disable lint, Clippy, or
type checks to make a change pass. Fix the code, or ask the maintainer.
