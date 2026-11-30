#!/usr/bin/env bash
# Downloads the Microsoft official ONNX Runtime dylib for Intel Mac (the last
# x86_64 macOS release — ONNX Runtime >= 1.24 no longer ships x86_64 macOS
# binaries, and ort-sys's own prebuilts never covered x86_64-apple-darwin)
# and installs it into "$RUNNER_TEMP/onnxruntime" (or /tmp outside CI).
# Prints the $LIB_DIR directory, which callers use to set ORT_LIB_LOCATION
# (and copy the dylib into the release bundle). stdout must carry nothing but
# that path — diagnostics go to stderr.
#
# The dylib is version-pinned here; physq/src/update.rs's INTEL_ORT_DYLIB_ASSET
# and the release workflow's bundling must match this VERSION.
set -euo pipefail

VERSION=1.23.2
DYLIB="libonnxruntime.${VERSION}.dylib"
# 配布アーカイブではなく dylib 本体のハッシュ。どの取得元から来ても、CI の
# キャッシュから復元されても、同じ値で検証する。
SHA256=8c9c78de65ea3786f987c0d980e9c1b13a3a5fbc6b3e2965ba05b450e6e4c054

# 以前の取得元 github.com/microsoft/onnxruntime は 2026-11-17 頃にリポジトリごと
# 消え（404）、Release の tgz も取れなくなった。特定の 1 か所が消えても壊れない
# よう、同じ dylib（SHA-256 一致を確認済み）を持つ独立した 2 か所を順に試す:
#   1. この dylib を Intel Mac 向けに同梱している physq 自身の Release
#      （その Release を消すときは、ここのタグを新しいものに変えること）
#   2. Microsoft 公式の NuGet パッケージ（公開済みの版は削除・差し替えできない）
RELEASE_URL="https://github.com/legrs/physics_notes/releases/download/physq-v0.1.9/${DYLIB}"
NUGET_URL="https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/${VERSION}/microsoft.ml.onnxruntime.${VERSION}.nupkg"
NUGET_DYLIB="runtimes/osx-x64/native/libonnxruntime.dylib"

DEST="${RUNNER_TEMP:-/tmp}/onnxruntime"
LIB_DIR="$DEST/lib"

is_pinned() { # is_pinned FILE
  [ -f "$1" ] && [ "$(shasum -a 256 "$1" | awk '{print $1}')" = "$SHA256" ]
}

# 5xx・タイムアウト等の一時障害だけを curl に再試行させる。--retry-all-errors は
# 404 まで再試行して次の取得元へ移るのが遅れるので付けない。--speed-* は、途中で
# 止まった転送を打ち切るため。
fetch() { # fetch URL FILE
  curl -fL --no-progress-meter --connect-timeout 30 --speed-limit 1024 --speed-time 60 \
    --retry 3 --retry-max-time 60 -o "$2" "$1"
}

from_release() { fetch "$RELEASE_URL" "$1"; }
from_nuget() { fetch "$NUGET_URL" "$1.nupkg" && unzip -p "$1.nupkg" "$NUGET_DYLIB" > "$1"; }

if ! is_pinned "$LIB_DIR/$DYLIB"; then
  WORK="$(mktemp -d "$DEST.XXXXXX")"
  trap 'rm -rf "$WORK"' EXIT
  ok=0
  # ランナー側のネットワーク不調に備え、間隔を空けて数回やり直す。
  for attempt in 1 2 3 4; do
    for source in from_release from_nuget; do
      if "$source" "$WORK/$DYLIB" && is_pinned "$WORK/$DYLIB"; then
        ok=1
        break 2
      fi
      echo "::warning::ONNX Runtime ${VERSION} (Intel Mac): ${source} failed or SHA-256 mismatch (attempt $attempt/4)" >&2
    done
    [ "$attempt" = 4 ] || sleep $((attempt * 30))
  done
  [ "$ok" = 1 ] || { echo "::error::ONNX Runtime ${VERSION} (Intel Mac): no source provided the pinned dylib" >&2; exit 1; }
  rm -rf "$DEST"
  mkdir -p "$LIB_DIR"
  mv "$WORK/$DYLIB" "$LIB_DIR/$DYLIB"
fi
# ort-sys の -lonnxruntime が探す名前。実体はバージョン付き（dylib の install name）。
ln -sf "$DYLIB" "$LIB_DIR/libonnxruntime.dylib"

echo "$LIB_DIR"
