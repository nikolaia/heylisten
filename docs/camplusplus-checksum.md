# CAM++ embedding checksum re-pin (2026-11)

## What changed

`build.rs` pins the SHA-256 of
`3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx` from the sherpa-onnx
[`speaker-recongition-models`](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-recongition-models)
release.

| | SHA-256 | Notes |
| --- | --- | --- |
| Previous pin | `aa3cfc16963a10586a9393f5035d6d6b57e98d358b347f80c2a30bf4f00ceba2` | Matched the asset before 2026-11-19 |
| Current pin | `53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b` | Matches the live release asset and that release’s `checksum.txt` (verified 2026-11-30) |

The GitHub release asset’s `updated_at` is **2026-11-19T07:54:53Z** (in-place replace under the same filename).

## Upstream reason

[k2-fsa/sherpa-onnx#4237](https://github.com/k2-fsa/sherpa-onnx/pull/4237) (merged 2026-11-19, “3dspeaker: export CAM++ segment pooling with `count_include_pad=False`”, fixes [#4201](https://github.com/k2-fsa/sherpa-onnx/issues/4201)):

- CAM++ `AveragePool` nodes were exported with `count_include_pad=1`, which made embeddings **length-dependent** on onnxruntime ≤1.28 (the version sherpa-onnx bundles): e.g. 2.0 s vs 2.3 s of silence could yield cosine ~0.15 instead of ~1.0 vs PyTorch.
- Re-export sets `count_include_pad=0`. Weights are unchanged; only those AveragePool attributes differ. Upstream measured min cosine to PyTorch returning to 1.0 across many frame lengths.

csukuangfj then refreshed the published ONNX files on the `speaker-recongition-models` release (and later `checksum.txt`). Related follow-ups in sherpa-onnx v2.0.2 / v2.0.3 release notes also mention CAM++ AveragePool / Pad cleanup.

## Verification done here

- Downloaded the live release URL and confirmed SHA-256 `53cab20b…` (same as release `checksum.txt`).
- **Not** re-run heyListen speaker diarization A/B on this agent (Linux environment cannot link the full sherpa stack the same way as macOS CI). Upstream #4237 already reports cosine recovery for this model family; the pin change is required for builds to fetch the only published asset.

## Also in this change

`Cargo.lock` patch bumps unrelated to CAM++ but needed for `cargo audit` on CI:

- `cookie` 0.18.2 → 0.18.3 ([RUSTSEC-2026-0594](https://rustsec.org/advisories/RUSTSEC-2026-0594))
- `url` 2.5.8 → 2.5.9 ([RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592))
