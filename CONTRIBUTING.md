# Contributing

Bug reports and small fixes are welcome. Please open an issue before you start on something larger, so that nobody works for nothing.

- machand drives the app windows of a Mac. The most useful report has the request, the whole answer and what was really on the screen. Take out names and texts that are private.
- `cargo test` runs on any system. The part that talks to macOS has no automatic tests, because a test machine cannot grant the two permissions. Try a change on a Mac with `examples/packing-list.swift` and say in the pull request what you ran.
- machand, winhand and droidhand share one [protocol](https://github.com/safzanpirani/winhand/blob/main/docs/protocol.md). A change to requests or answers has to fit all three.
- Code taken from another project needs its licence in the notices.

By contributing you agree that your work is licensed under MIT and Apache-2.0, like the rest.
