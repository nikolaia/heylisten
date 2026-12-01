# Homebrew tap sources

Copy these into [`nikolaia/homebrew-tap`](https://github.com/nikolaia/homebrew-tap) `Casks/` (and merge `TAP-README.md` into that repo's README).

- `heylisten.rb` — Stable; `conflicts_with` Nightly
- `heylisten@nightly.rb` — Nightly rolling zip; version `nightly`; upgrade with `--greedy`

The Nightly workflow updates `heylisten@nightly`'s `sha256` when `HOMEBREW_TAP_TOKEN` is set on this repo.
