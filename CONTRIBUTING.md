# Contributing to ClipZero

Thanks for wanting to help! Bug reports, game detection fixes and small quality-of-life
improvements are all welcome.

## Reporting a bug

Open an [issue](https://github.com/al3xwarrior/ClipZero/issues) with:

- what you did, what you expected, and what happened instead;
- your ClipZero version (Settings › About), Windows version and graphics card;
- the log if it helps: Settings › About › *Open log folder*, then attach `clipzero.log`.
  Turn on *Developer mode* first for more detail. Check the log for anything you'd rather not
  share (it names your games and clip files) before posting it.

A game that isn't detected? Say which game and its `.exe` name; the list is in `src/games.json`.

## Changing code

1. Read [docs/BUILDING.md](docs/BUILDING.md) to build it, and [DEVELOPMENT.md](DEVELOPMENT.md)
   for how it works and the decisions behind it.
2. Keep changes small and focused, one thing per pull request. For anything bigger than a fix,
   open an issue first so we can agree on the approach.
3. Run `cargo test` and try the change in the app before opening the pull request.
4. Describe what changed and how you tested it.

ClipZero aims to stay light: prefer the Windows APIs and crates it already uses over adding
new dependencies, and keep recording overhead as low as it is today.

## License of contributions

By contributing, you agree that your contribution is licensed under the project's
[MIT License](LICENSE), and that you have the right to license it that way.

The ClipZero name and logo are not covered by the MIT License; see the README.
