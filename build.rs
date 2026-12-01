//! Fetches the speaker-recognition and echo-cancellation models at build time, so they can be
//! embedded in the binary. Each is pinned to a SHA-256.

use std::path::Path;
use std::process::Command;

const RELEASES: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download";

fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let out = Path::new(&out);

    // pyannote segmentation 3.0 (MIT), shipped by sherpa-onnx as a tarball.
    let segmentation = out.join("segmentation.onnx");
    if !verified(&segmentation, "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079") {
        let tarball = out.join("segmentation.tar.bz2");
        download(&format!("{RELEASES}/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2"), &tarball);
        run(Command::new("tar").arg("xjf").arg(&tarball).arg("-C").arg(out));
        std::fs::rename(out.join("sherpa-onnx-pyannote-segmentation-3-0/model.onnx"), &segmentation).unwrap();
        assert!(verified(&segmentation, "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079"));
    }

    // 3D-Speaker CAM++ speaker embeddings, Chinese + English (Apache-2.0).
    //
    // SHA pinned to the GitHub release asset under `speaker-recongition-models` (also listed in
    // that release's `checksum.txt`). On 2026-11-19 csukuangfj replaced the asset in place after
    // sherpa-onnx#4237 / #4201: CAM++ `AveragePool` nodes were re-exported with
    // `count_include_pad=0` so onnxruntime ≤1.28 (bundled by sherpa-onnx) matches PyTorch on
    // non-aligned lengths. Previous pin `aa3cfc16…` no longer matches the published file
    // (`53cab20b…`). See `docs/camplusplus-checksum.md`.
    let embedding = out.join("embedding.onnx");
    const EMBEDDING_SHA: &str = "53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b";
    if !verified(&embedding, EMBEDDING_SHA) {
        download(
            &format!("{RELEASES}/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx"),
            &embedding,
        );
        assert!(verified(&embedding, EMBEDDING_SHA));
    }
    // Silero VAD v5 (MIT), as shipped by sherpa-onnx: tells speech from silence and noise.
    let vad = out.join("vad.onnx");
    if !verified(&vad, "6b99cbfd39246b6706f98ec13c7c50c6b299181f2474fa05cbc8046acc274396") {
        download(&format!("{RELEASES}/asr-models/silero_vad_v5.onnx"), &vad);
        assert!(verified(&vad, "6b99cbfd39246b6706f98ec13c7c50c6b299181f2474fa05cbc8046acc274396"));
    }

    // DTLN-aec echo cancellation, 128 units (MIT, Nils L. Westhausen), as ONNX from Anarlog
    // (MIT, Fastrepl), pinned to a commit.
    const ANARLOG: &str = "https://raw.githubusercontent.com/fastrepl/anarlog/4d6187bb3559262d8fb650c5b4f5810171247396/crates/aec/data/models";
    for (name, sha256) in [
        ("model_128_1.onnx", "a060e46a6bebed03d6360262d814851dc6c2806cec7c1b6a388e617cae7c082c"),
        ("model_128_2.onnx", "6b6e312f701a3fad2aac2981ca1ed978d25dffa0bc8da9f33235a2e91f56705a"),
    ] {
        let path = out.join(format!("aec_{name}"));
        if !verified(&path, sha256) {
            download(&format!("{ANARLOG}/{name}"), &path);
            assert!(verified(&path, sha256), "{name} has the wrong checksum");
        }
    }
    // Commit SHA for Nightly update checks and About (CI may set HEYLISTEN_GIT_SHA).
    let sha = std::env::var("HEYLISTEN_GIT_SHA").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    });
    println!("cargo:rustc-env=HEYLISTEN_GIT_SHA={sha}");
    println!("cargo:rerun-if-env-changed=HEYLISTEN_GIT_SHA");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=.git/HEAD");
}

fn download(url: &str, dest: &Path) {
    // HTTPS only, redirects included; the SHA-256 check below is what makes the file trustworthy.
    run(Command::new("curl").args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "-o"]).arg(dest).arg(url));
}

fn verified(path: &Path, sha256: &str) -> bool {
    if !path.exists() {
        return false;
    }
    let tool = if cfg!(target_os = "macos") { vec!["shasum", "-a", "256"] } else { vec!["sha256sum"] };
    let output = Command::new(tool[0]).args(&tool[1..]).arg(path).output().unwrap();
    String::from_utf8_lossy(&output.stdout).starts_with(sha256)
}

fn run(cmd: &mut Command) {
    let status = cmd.status().unwrap_or_else(|e| panic!("can't run {cmd:?}: {e}"));
    assert!(status.success(), "{cmd:?} failed");
}
