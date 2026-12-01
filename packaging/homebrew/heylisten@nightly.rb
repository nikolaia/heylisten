cask "heylisten@nightly" do
  # Rolling Nightly: same version string each day; the Nightly workflow refreshes sha256.
  # `brew upgrade` alone skips when version is unchanged — use:
  #   brew upgrade --cask --greedy heylisten@nightly
  # (or `brew reinstall --cask heylisten@nightly`).
  version "nightly"
  # nightly_commit: pending
  sha256 :no_check

  url "https://github.com/nikolaia/heylisten/releases/download/nightly/heyListen-macos-arm64.zip"
  name "heyListen"
  desc "Local-only meeting transcription and summaries for Norwegian meetings (Nightly)"
  homepage "https://github.com/nikolaia/heylisten"

  conflicts_with cask: "heylisten"

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "heyListen.app"
  binary "#{appdir}/heyListen.app/Contents/MacOS/heylisten"

  # Only with `brew uninstall --zap`: the models, meeting transcripts, kept audio and settings.
  # Notes in your notes folder are never touched.
  zap trash: [
    "~/.config/heylisten",
    "~/Library/Application Support/heylisten",
  ]
end
