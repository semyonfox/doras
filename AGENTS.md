# doras

attribution: on

A remote shell used like `ssh`. Read `docs/spec.md` before changing behaviour and update it in the same change. Evidence is in `docs/research.md`.

- Check the Linux build with `cargo fmt --check`, `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`. Run the isolated command check in the README after changing login, transport or command handling.
- `bench/commands.py` compares the default cold and shared command paths with OpenSSH and its ControlMaster. It needs the private namespaces in the README.
- `tests/recordings` holds typed sessions of real programs. `cargo test` replays them through the prediction code. Both password recordings (`secret`, `typeahead`) must show no private keys and no wrong guesses at any delay. Record new ones with `bench/record.py`, and remove names, paths and IDs before adding them.
- `bench/terminal.py` checks terminals and `bench/compare.py` times them against Mosh and OpenSSH. Copy the binary aside before changing behaviour, so there is something to compare with.
- Change `terminal::VERSION` when the terminal messages change and the crate version for every build that goes on another machine. Commands and `doras update` have to keep working between terminal versions.
- `bench/bench.py` compares ssh and mosh over a simulated link and needs root.
- This repo is public. No private machine names, addresses or transcripts in it.
