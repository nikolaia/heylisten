# nikolaia's Homebrew tap

[heyListen](https://github.com/nikolaia/heylisten): local-only meeting transcription and summaries for Norwegian meetings, on Apple Silicon Macs.

**Stable** (versioned `v*` releases):

```bash
brew install --cask nikolaia/tap/heylisten
brew upgrade --cask heylisten        # later updates
```

**Nightly** (rolling prerelease; cask version is `nightly-<shortsha>`):

```bash
brew install --cask nikolaia/tap/heylisten@nightly
brew upgrade --cask heylisten@nightly
```

The two casks conflict: uninstall one before installing the other.

This installs `heyListen.app` in Applications and the `heylisten` command.

**After installing or upgrading, open heyListen from Applications once** and click *Open Anyway* under System Settings → Privacy & Security. heyListen isn't notarized by Apple yet, so until you do, macOS blocks the app and the `heylisten` command too (it quits without a word).

Both casks are updated by [this repo's workflow](.github/workflows/update.yml) (hourly): it only moves to a zip that matches the published checksum and was built by heyListen's own workflow (`gh attestation verify`). No credentials from the heyListen repo are needed.

`brew uninstall --zap heylisten` / `brew uninstall --zap heylisten@nightly` also removes heyListen's models, meeting transcripts, kept audio and settings. Your notes are never touched.

Bug reports and ideas go to [the heyListen repo](https://github.com/nikolaia/heylisten/issues).
