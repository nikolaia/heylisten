# Homebrew tap sources

Copy these into [`nikolaia/homebrew-tap`](https://github.com/nikolaia/homebrew-tap) `Casks/` (and merge `TAP-README.md` / `update.yml` into that repo).

- `heylisten.rb` — Stable; `conflicts_with` Nightly
- `heylisten@nightly.rb` — Nightly rolling zip; version `nightly-<shortsha>` (bumped by the tap's update workflow)
- `update.yml` — Stable + Nightly jobs (checksum + attestation); no token from heyListen

The heyListen Nightly workflow only publishes the prerelease (+ attestation). The tap polls and updates itself.
