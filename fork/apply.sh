#!/usr/bin/env bash
# Puts vsbridge into a clone of GoyDevv/Horizon-Android so its own native-mods workflow builds it.
#
#   ./fork/apply.sh /path/to/Horizon-Android
#
# What it changes in that clone:
#   1. adds native-mods/vsbridge/ (the bundle: horizon-native.json + mixins/vsbridge/{horizon-mixin.toml,src/})
#   2. adds `vsbridge` to native-mods/prebuilt.txt, so every prebuilt build carries it
#   3. adds flate2 to the crate manifest native_stage_bundles.py generates for [api] mods — the one
#      dependency the build does not provide and vsbridge cannot do without (zlib for LOD sections)
#   4. checks the tag the workflow builds exists, and prints the exact dispatch command
#
# It does not touch the game's source, commit, or push anything.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
target="${1:-}"
[ -n "$target" ] || { echo "usage: $0 /path/to/Horizon-Android" >&2; exit 2; }
target="$(cd "$target" && pwd)"
[ -f "$target/packaging/android/native_stage_bundles.py" ] || {
  echo "$target is not a Horizon-Android checkout (no packaging/android/native_stage_bundles.py)" >&2
  exit 2
}

echo "== bundle"
mkdir -p "$target/native-mods"
rm -rf "$target/native-mods/vsbridge"
cp -r "$root/fork/native-mods/vsbridge" "$target/native-mods/vsbridge"
find "$target/native-mods/vsbridge" -type f | sed "s|$target/|  |" | sort

echo "== prebuilt.txt"
if ! grep -qx 'vsbridge' "$target/native-mods/prebuilt.txt"; then
  printf 'vsbridge\n' >> "$target/native-mods/prebuilt.txt"
  echo "  added vsbridge"
else
  echo "  already there"
fi

echo "== flate2 in the generated [api] manifest"
if python3 - "$target/packaging/android/native_stage_bundles.py" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1]); s = p.read_text()
old = r'''                    f'serde_json = "1"\nglam = "0.30"\nlog = "0.4"\ntoml = "1.1"\n'
'''
new = old + r'''                    f'flate2 = {{ version = "1", default-features = false, features = ["rust_backend"] }}\n'
'''
if 'flate2' in s:
    print("  already patched"); raise SystemExit(0)
if s.count(old) != 1:
    print("  the manifest block is not the shape this script knows; apply patches/native_stage_bundles-flate2.diff by hand")
    raise SystemExit(1)
p.write_text(s.replace(old, new))
print("  patched")
PY
then :; else echo "  FAILED: patch it by hand (fork/patches/native_stage_bundles-flate2.diff)" >&2; exit 1; fi

echo "== tags"
git -C "$target" tag --list 'v*' | tail -5 | sed 's/^/  /'
cat <<'EOF'

Next, in that clone:
  git add -A && git commit -m "native-mods: vsbridge, and flate2 for [api] mods" && git push
  git tag v<version>            # a tag the workflow's checkout can use; forks do not copy tags
  git push origin v<version>

Then GitHub > Actions > native-mods > Run workflow:
  version: <version>            # the tag, without the v — the tag must exist in YOUR fork
  mods:    vsbridge
EOF
