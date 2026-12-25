#!/usr/bin/env python3
"""Check chart shaders and block-area composition through the iOS pipeline.

The desktop regression (check-block-shaders.py) needs the desktop CLI, an
external FFmpeg and a Vulkan device, none of which an iOS build has. This driver
renders the same fixtures through apple_render (Metal + prpr) on an Apple host
and checks the encoded videos with FFmpeg.
"""
import argparse
import json
import os
import runpy
import subprocess
import tempfile
import zipfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]

# 噪域 (RPE noise skins) derives its uv from gl_FragCoord, which the Metal
# conversion may or may not keep in GLSL's bottom-left convention. A gradient
# that only depends on gl_FragCoord.y answers that without guessing: the red
# channel has to grow towards the top of the encoded frame.
FRAGCOORD_GLSL = """#version 100
precision mediump float;
varying lowp vec2 uv;
uniform sampler2D screenTexture;
void main() {
    gl_FragColor = vec4(clamp(gl_FragCoord.y / 180.0, 0.0, 1.0), 0.0, 0.0, 1.0);
}
"""


def desktop_helpers():
    return runpy.run_path(str(Path(__file__).with_name("check-block-shaders.py")))


def make_fragcoord_fixture(folder, make_fixture):
    folder.mkdir(parents=True, exist_ok=True)
    chart_path = make_fixture(folder)
    with zipfile.ZipFile(chart_path) as source:
        members = {name: source.read(name) for name in source.namelist()}
    extra = json.loads(members["extra.json"])
    extra["effects"] = [{
        "start": [0, 0, 1], "end": [3, 0, 1],
        "shader": "/fragcoord.glsl", "global": True, "vars": {},
    }]
    members["extra.json"] = json.dumps(extra).encode()
    members["fragcoord.glsl"] = FRAGCOORD_GLSL.encode()
    for stale in ("local.glsl", "global.glsl"):
        members.pop(stale, None)
    with zipfile.ZipFile(chart_path, "w", zipfile.ZIP_DEFLATED) as out:
        for name, data in members.items():
            out.writestr(name, data)
    return chart_path


def _red_strip(path, y):
    raw = subprocess.check_output([
        "ffmpeg", "-v", "error", "-i", str(path), "-vf",
        f"crop=320:16:0:{y},scale=1:1:flags=area", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
    ])
    frames = [raw[index] for index in range(0, len(raw), 3)]
    return sum(frames) / max(len(frames), 1)


def check_fragcoord(path):
    top, bottom = _red_strip(path, 4), _red_strip(path, 160)
    # A frame that never ran the effect stays green on both strips, so this also
    # fails when the shader silently does nothing.
    assert top > bottom + 20, (top, bottom)
    return top, bottom


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--assets", type=Path, default=ROOT / "src-tauri/assets")
    parser.add_argument("--manifest", type=Path, default=ROOT / "src-tauri/Cargo.toml")
    args = parser.parse_args()

    desktop = desktop_helpers()
    make_fixture, check = desktop["make_fixture"], desktop["check"]

    with tempfile.TemporaryDirectory(prefix="phi-apple-block-shaders-") as temp:
        root = Path(temp)
        # Every fixture is called blocks.pez, so each needs its own folder, and
        # make_fixture only writes into a folder that already exists.
        for name in ("blocks", "identity"):
            (root / name).mkdir(parents=True, exist_ok=True)
        chart = make_fixture(root / "blocks")
        hit_chart = make_fixture(root / "identity", identity=True)
        fragcoord_chart = make_fragcoord_fixture(root / "fragcoord", make_fixture)
        out = root / "out"
        env = {
            **os.environ,
            "PHI_TKC_APPLE_SHADER_CHART": str(chart),
            "PHI_TKC_APPLE_SHADER_HIT_CHART": str(hit_chart),
            "PHI_TKC_APPLE_SHADER_FRAGCOORD_CHART": str(fragcoord_chart),
            "PHI_TKC_APPLE_SHADER_ASSETS": str(args.assets.resolve()),
            "PHI_TKC_APPLE_SHADER_OUT": str(out),
        }
        subprocess.run(
            [
                "cargo", "test", "--locked", "--manifest-path", str(args.manifest),
                "--lib", "--features", "apple-render-check",
                "apple_metal_block_shader_fixtures", "--", "--nocapture", "--test-threads=1",
            ],
            check=True,
            cwd=ROOT,
            env=env,
            timeout=1800,
        )

        for index, flags in enumerate([[], ["--ui-above-ba"], ["--no-effect"]]):
            path = out / f"test-{index}.mp4"
            check(path, "--no-effect" in flags)
            print(f"Passed Apple/Metal block shaders {flags}")

        peaks = []
        for label in ("off", "on"):
            luminance = subprocess.check_output([
                "ffmpeg", "-v", "error", "-i", str(out / f"hit-{label}.mp4"), "-vf",
                "crop=32:26:64:122,scale=1:1:flags=area", "-pix_fmt", "gray", "-f", "rawvideo", "-",
            ])
            peaks.append(max(luminance))
        assert peaks[1] > peaks[0] + 5, peaks
        print("Passed Apple/Metal off-centre particle placement", peaks)

        print("Passed Apple/Metal gl_FragCoord orientation", check_fragcoord(out / "fragcoord.mp4"))


if __name__ == "__main__":
    main()