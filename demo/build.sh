#!/usr/bin/env bash
# Builds the browser demo into demo/site/.
#   demo/build.sh FONT_DIR [SAMPLE_DIR]
# FONT_DIR must hold the font files listed in FONTS inside demo/index.html
# (any OFL/Apache-licensed fonts work; edit the list to match).
# SAMPLE_DIR (optional) holds .docx/.xlsx/.pptx files named as in SAMPLES.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$here/.."
fonts="${1:?usage: demo/build.sh FONT_DIR [SAMPLE_DIR]}"
samples="${2:-}"
out="$here/site"
rustup target add wasm32-unknown-unknown >/dev/null
cargo build --release --target wasm32-unknown-unknown -p officelite-wasm --manifest-path "$root/Cargo.toml"
rm -rf "$out" && mkdir -p "$out/fonts"
cp "$root/target/wasm32-unknown-unknown/release/officelite_wasm.wasm" "$out/officelite.wasm"
cp "$fonts"/* "$out/fonts/"
python3 - "$samples" "$out/samples.json" <<'PY'
import base64, json, os, sys
src, dst = sys.argv[1], sys.argv[2]
data = {}
if src:
    for f in sorted(os.listdir(src)):
        if f.lower().endswith((".docx", ".xlsx", ".pptx")):
            data[f] = base64.b64encode(open(os.path.join(src, f), "rb").read()).decode()
json.dump(data, open(dst, "w"))
PY
{ printf '<!doctype html><html><head><meta charset=utf-8></head><body>'; cat "$here/index.html"; printf '</body></html>'; } > "$out/index.html"
echo "demo built in $out — serve it with: python3 -m http.server -d $out 8000"
