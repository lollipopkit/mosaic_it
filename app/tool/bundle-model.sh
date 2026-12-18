#!/usr/bin/env bash
# Stages the pinned detector model and its .json sidecar for <variant> (`tiled`,
# `litert`, or `coreml`) from models/manifest.toml into <dest_dir> during app
# builds so the compiled app runs 100% offline without committing binary weights.
#
# Usage:
#   app/tool/bundle-model.sh <tiled|litert|coreml> <dest_dir>
#
# Resolution order (offline-first):
#   1. $MOSAIC_IT_MODEL_DIR/$file (or legacy $UNSEEN_MODEL_DIR) if set and hash-verified
#   2. Cached download in app/.dart_tool/unseen-models/<version>/
#   3. Download from the manifest's `url` (build-time only; verified by BLAKE3)
set -euo pipefail
export PATH="/opt/homebrew/bin:/usr/local/bin:${HOME}/.cargo/bin:${PATH}"

variant=${1:?usage: bundle-model.sh <tiled|litert|coreml> <dest_dir>}
dest=${2:?usage: bundle-model.sh <tiled|litert|coreml> <dest_dir>}

app_dir=$(cd -- "$(dirname "$0")/.." && pwd)
repo_dir=$(cd -- "$app_dir/.." && pwd)
manifest="$repo_dir/models/manifest.toml"
cache_root="$app_dir/.dart_tool/unseen-models"

# Pick the highest SemVer published entry in MIN_FORMAT..=FORMAT (2..=4) for <variant>.
entry=$(awk -v want="$variant" '
  /^\[\[model\]\]/ { flush(); next }
  /^version[[:space:]]*=/        { v = unquote($0) }
  /^variant[[:space:]]*=/        { var = unquote($0) }
  /^file[[:space:]]*=/           { f = unquote($0) }
  /^blake3[[:space:]]*=/         { b3 = unquote($0) }
  /^sidecar_blake3[[:space:]]*=/ { sb3 = unquote($0) }
  /^url[[:space:]]*=/            { u = unquote($0) }
  /^format[[:space:]]*=/         { fmt = $0; sub(/^[^=]*=[[:space:]]*/, "", fmt); sub(/[[:space:]]*$/, "", fmt) }
  END { flush(); if (best != "") print best }
  function unquote(s) { sub(/^[^"]*"/, "", s); sub(/".*$/, "", s); return s }
  function newer(a, b,    pa, pb, i) {
    if (b == "") return 1
    split(a, pa, "."); split(b, pb, ".")
    for (i = 1; i <= 3; i++) {
      if (pa[i] + 0 > pb[i] + 0) return 1
      if (pa[i] + 0 < pb[i] + 0) return 0
    }
    return 0
  }
  function flush() {
    if (fmt == "") fmt = 1
    if (var == want && u != "" && fmt + 0 >= 2 && fmt + 0 <= 4 && newer(v, best_v)) {
      best_v = v
      best = v "\t" f "\t" b3 "\t" sb3 "\t" u
    }
    v = var = f = b3 = sb3 = u = fmt = ""
  }
' "$manifest")
[ -n "$entry" ] || { echo "bundle-model: no runnable $variant release in $manifest" >&2; exit 1; }
IFS=$'\t' read -r version file blake3 sidecar_blake3 url <<< "$entry"

stamp_content=$(printf '%s\n%s\n%s\n%s\n' "$version" "$file" "$blake3" "$sidecar_blake3")

hash_of() {
  local p=$1
  if command -v b3sum >/dev/null 2>&1; then
    b3sum --no-names "$p"
  elif command -v python3 >/dev/null 2>&1 && python3 -c "import blake3" 2>/dev/null; then
    python3 -c "import blake3, pathlib, sys; print(blake3.blake3(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())" "$p"
  else
    return 1
  fi
}

verify_pair() {
  local m=$1
  [ -f "$m" ] && [ -f "$m.json" ] || return 1
  local got_m got_s
  if got_m=$(hash_of "$m") && got_s=$(hash_of "$m.json"); then
    [ "$got_m" = "$blake3" ] && [ "$got_s" = "$sidecar_blake3" ]
    return $?
  fi
  # Fallback to mosaic_it CLI verify, requiring exact version and variant match.
  local cli="$repo_dir/target/release/mosaic_it" out
  if [ -x "$cli" ]; then
    out=$("$cli" models verify --manifest "$manifest" "$m" 2>&1) || return 1
  else
    out=$(cargo run --manifest-path "$repo_dir/Cargo.toml" -q --release -p mosaic_it -- \
      models verify --manifest "$manifest" "$m" 2>&1) || return 1
  fi
  grep -qF "(unseen-det $version $variant)" <<< "$out"
}

tmp_dir=""
cleanup() {
  if [ -n "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}
trap cleanup EXIT

staged_name="$file"
if [[ "$file" == *.mlmodelc.tar ]]; then
  staged_name="${file%.tar}"
elif [[ "$file" == *.mlmodelc.zip ]]; then
  staged_name="${file%.zip}"
fi

bundle_tree_digest() {
  local bundle=$1
  python3 - "$bundle" "$bundle.json" <<'PY'
import hashlib, os, pathlib, sys

root = pathlib.Path(sys.argv[1])
sidecar = pathlib.Path(sys.argv[2])
if not root.is_dir() or not sidecar.is_file() or sidecar.is_symlink():
    raise SystemExit(1)

entries = []
for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
    dirnames.sort()
    filenames.sort()
    dp = pathlib.Path(dirpath)
    for d in dirnames:
        if (dp / d).is_symlink():
            raise SystemExit(1)
    for fn in filenames:
        full = dp / fn
        if full.is_symlink() or not full.is_file():
            raise SystemExit(1)
        rel = full.relative_to(root).as_posix()
        entries.append((rel, full))

entries.sort(key=lambda item: item[0])
h = hashlib.sha256()
h.update(b"unseen-bundle-tree-v2\0")
for label, full in [("__sidecar__", sidecar), *entries]:
    size = full.stat().st_size
    h.update(label.encode("utf-8"))
    h.update(b"\0")
    h.update(size.to_bytes(8, "little"))
    with full.open("rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
print(h.hexdigest())
PY
}

verify_staged_archive_bundle() {
  local bundle=$1 want_digest=$2
  [ -n "$want_digest" ] || return 1
  [ -d "$bundle" ] && [ -f "$bundle.json" ] && [ -f "$bundle/coremldata.bin" ] || return 1
  local got_s got_tree
  if got_s=$(hash_of "$bundle.json"); then
    [ "$got_s" = "$sidecar_blake3" ] || return 1
  fi
  got_tree=$(bundle_tree_digest "$bundle") || return 1
  [ "$got_tree" = "$want_digest" ]
}

verify_archive_safe() {
  local archive=$1 want_prefix=$2
  python3 - "$archive" "$want_prefix" <<'PY'
import pathlib, stat, sys, tarfile, zipfile

archive, prefix = pathlib.Path(sys.argv[1]), sys.argv[2]

def check_member(name: str, is_link: bool) -> None:
    if is_link:
        raise SystemExit(f"bundle-model: refusing symlink in archive: {name}")
    p = pathlib.PurePosixPath(name)
    if p.is_absolute() or ".." in p.parts:
        raise SystemExit(f"bundle-model: refusing unsafe archive path: {name}")
    parts = [part for part in p.parts if part not in ("", ".")]
    if not parts or parts[0] != prefix:
        raise SystemExit(f"bundle-model: unexpected archive member outside {prefix}/: {name}")

if archive.name.endswith(".tar"):
    with tarfile.open(archive, "r:*") as tf:
        for m in tf.getmembers():
            check_member(m.name, m.issym() or m.islnk())
elif archive.name.endswith(".zip"):
    with zipfile.ZipFile(archive, "r") as zf:
        for info in zf.infolist():
            mode = info.external_attr >> 16
            check_member(info.filename, stat.S_ISLNK(mode))
else:
    raise SystemExit(f"bundle-model: unsupported archive format: {archive}")
PY
}

mkdir -p "$dest"
if [ -f "$dest/bundled.stamp" ]; then
  if [ "$staged_name" = "$file" ]; then
    if [ "$(cat "$dest/bundled.stamp")" = "$stamp_content" ] && verify_pair "$dest/$file"; then
      exit 0
    fi
  else
    stamp_lines=$(wc -l < "$dest/bundled.stamp" | tr -d ' ')
    stamp_head=$(sed -n '1,4p' "$dest/bundled.stamp")
    stamp_tree=$(sed -n '5p' "$dest/bundled.stamp")
    if [ "$stamp_lines" = "5" ] && [ "$stamp_head" = "$stamp_content" ] && verify_staged_archive_bundle "$dest/$staged_name" "$stamp_tree"; then
      exit 0
    fi
  fi
fi

src_model=""
# TODO: remove UNSEEN_MODEL_DIR fallback after migration.
model_dir="${MOSAIC_IT_MODEL_DIR:-${UNSEEN_MODEL_DIR:-}}"
if [ -n "$model_dir" ] && verify_pair "$model_dir/$file"; then
  src_model="$model_dir/$file"
else
  cache_dir="$cache_root/$version"
  mkdir -p "$cache_dir"
  if ! verify_pair "$cache_dir/$file"; then
    tmp_dir=$(mktemp -d "$cache_dir/.dl.XXXXXX")
    base="${url%/}"
    echo "bundle-model: downloading unseen-det $version ($variant) from $base" >&2
    curl -fsSL "$base/$file" -o "$tmp_dir/$file"
    curl -fsSL "$base/$file.json" -o "$tmp_dir/$file.json"
    verify_pair "$tmp_dir/$file" || {
      echo "bundle-model: BLAKE3 mismatch for $version ($variant)" >&2
      exit 1
    }
    mv -f "$tmp_dir/$file" "$cache_dir/$file"
    mv -f "$tmp_dir/$file.json" "$cache_dir/$file.json"
    rm -rf "$tmp_dir"
    tmp_dir=""
  fi
  src_model="$cache_dir/$file"
fi

# Stage and validate everything in a temp directory before touching existing files in dest.
tmp_dir=$(mktemp -d "$dest/.stage.XXXXXX")
if [[ "$file" == *.mlmodelc.tar ]]; then
  verify_archive_safe "$src_model" "$staged_name"
  tar -xf "$src_model" -C "$tmp_dir"
  [ -d "$tmp_dir/$staged_name" ] && [ -f "$tmp_dir/$staged_name/coremldata.bin" ] || {
    echo "bundle-model: archive $file missing valid $staged_name/" >&2
    exit 1
  }
elif [[ "$file" == *.mlmodelc.zip ]]; then
  verify_archive_safe "$src_model" "$staged_name"
  unzip -q "$src_model" -d "$tmp_dir"
  [ -d "$tmp_dir/$staged_name" ] && [ -f "$tmp_dir/$staged_name/coremldata.bin" ] || {
    echo "bundle-model: archive $file missing valid $staged_name/" >&2
    exit 1
  }
else
  cp "$src_model" "$tmp_dir/$staged_name"
fi
cp "$src_model.json" "$tmp_dir/$staged_name.json"
if [ "$staged_name" != "$file" ]; then
  tree_digest=$(bundle_tree_digest "$tmp_dir/$staged_name")
  printf '%s\n%s\n' "$stamp_content" "$tree_digest" > "$tmp_dir/bundled.stamp"
else
  printf '%s\n' "$stamp_content" > "$tmp_dir/bundled.stamp"
fi
rm -rf "$dest/bundled.stamp" \
  "$dest"/*.onnx "$dest"/*.onnx.json \
  "$dest"/*.tflite "$dest"/*.tflite.json \
  "$dest"/*.mlmodelc "$dest"/*.mlmodelc.json \
  "$dest"/*.mlpackage "$dest"/*.mlpackage.json
mv -f "$tmp_dir/$staged_name" "$dest/$staged_name"
mv -f "$tmp_dir/$staged_name.json" "$dest/$staged_name.json"
mv -f "$tmp_dir/bundled.stamp" "$dest/bundled.stamp"
rm -rf "$tmp_dir"
tmp_dir=""
echo "bundle-model: staged $version ($variant) -> $dest/$staged_name" >&2
