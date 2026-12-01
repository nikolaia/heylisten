# nikolaia's Homebrew tap

[heyListen](https://github.com/nikolaia/heylisten): local-only meeting transcription and summaries for Norwegian meetings, on Apple Silicon Macs.

**Stable** (versioned `v*` releases):

```bash
brew install --cask nikolaia/tap/heylisten
brew upgrade --cask heylisten        # later updates
```

**Nightly** (rolling prerelease; compared in-app by git commit):

```bash
brew install --cask nikolaia/tap/heylisten@nightly
brew upgrade --cask --greedy heylisten@nightly   # version stays "nightly"; --greedy (or reinstall) is required
```

The two casks conflict: uninstall one before installing the other.

This installs `heyListen.app` in Applications and the `heylisten` command.

**After installing or upgrading, open heyListen from Applications once** and click *Open Anyway* under System Settings → Privacy & Security. heyListen isn't notarized by Apple yet, so until you do, macOS blocks the app and the `heylisten` command too (it quits without a word).

The **stable** cask follows heyListen's releases on its own: [a workflow](.github/workflows/update.yml) checks every hour and only moves to a release whose zip matches its published checksum and was built by heyListen's own release workflow (verified with `gh attestation verify`). The **Nightly** cask is refreshed by heyListen's [nightly workflow](https://github.com/nikolaia/heylisten/blob/main/.github/workflows/nightly.yml) (rolling zip URL + SHA-256).

`brew uninstall --zap heylisten` / `brew uninstall --zap heylisten@nightly` also removes heyListen's models, meeting transcripts, kept audio and settings. Your notes are never touched.

Bug reports and ideas go to [the heyListen repo](https://github.com/nikolaia/heylisten/issues).
