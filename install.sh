#!/bin/sh
# loom installer: curl -fsSL https://raw.githubusercontent.com/nlimpid/loom/main/install.sh | sh
#
# macOS: puts loom.app in /Applications (~/Applications when that is not
# writable) and copies the daemon to ~/.local/bin/loom. The app window is
# not that command: running it from a shell makes macOS kill it.
# Linux and Windows: the same app, from the archive nsh names for that
# machine, into ~/.local/opt, with the command linked the same way.
#
# A later release is the same command. The script reads latest.json, the
# manifest the app itself checks, and installs only a newer version. The
# archive is checked against the SHA-256 in that manifest. v0.0.1 has no
# manifest: it is the zip published with that release, and its SHA-256 is
# recorded here.
#
#   curl -fsSL https://raw.githubusercontent.com/nlimpid/loom/main/install.sh | sh
#   curl -fsSL ... | sh -s -- --version 0.0.1
#   curl -fsSL ... | sh -s -- --check
#
# LOOM_VERSION=0.0.1 does what --version does.

set -eu

repository=nlimpid/loom
app_id=dev.nsh.loom
app_name=loom
bin="${LOOM_BIN_DIR:-$HOME/.local/bin}"
requested="${LOOM_VERSION:-}"
check=

say() { printf '  %s\n' "$*"; }
die() { printf 'loom: %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] || die "--version needs a version, such as 0.0.2"
      requested=$2
      shift 2
      ;;
    --version=*) requested=${1#--version=}; shift ;;
    --check) check=1; shift ;;
    -h|--help)
      printf '%s\n' \
        "usage: curl -fsSL https://raw.githubusercontent.com/nlimpid/loom/main/install.sh | sh" \
        "       curl -fsSL ... | sh -s -- [--version <semver>] [--check]" \
        "  --version <semver>  install that release instead of the newest" \
        "  --check             say whether a newer version is out, and install nothing" \
        "The newest release is latest.json on the GitHub release. The app checks that" \
        "same file and replaces itself. Running this again does the same replacement."
      exit 0
      ;;
    *) die "unknown option $1 (--version <semver>, --check)" ;;
  esac
done

command -v curl >/dev/null 2>&1 || die "curl is required"

# Links are written with these paths. A relative HOME makes a link that
# only works in the directory the script was run from.
case "$HOME" in
  /*) ;;
  *) HOME=$(cd "$HOME" && pwd) ;;
esac
mkdir -p "$bin"
bin=$(cd "$bin" && pwd)

# Native processor. A shell under Rosetta reports x86_64 on Apple silicon.
machine=$(uname -m)
if [ "$(uname -s)" = Darwin ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
  machine=arm64
fi
case "$(uname -s)/$machine" in
  Darwin/arm64) platform=macos-aarch64; os=darwin ;;
  Darwin/x86_64) platform=macos-x86_64; os=darwin ;;
  Linux/x86_64|Linux/amd64) platform=linux-x86_64; os=linux ;;
  Linux/aarch64|Linux/arm64) platform=linux-aarch64; os=linux ;;
  MINGW*|MSYS*|CYGWIN*)
    case "$machine" in
      x86_64|amd64) platform=windows-x86_64 ;;
      aarch64|arm64) platform=windows-aarch64 ;;
      *) die "unsupported CPU: $machine" ;;
    esac
    os=windows
    ;;
  *) die "unsupported system: $(uname -s) $machine" ;;
esac

# 1 when a is strictly newer than b. Both are dotted numbers; a missing
# part is 0, and a pre-release suffix is ignored, as nsh compares versions.
newer() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    split(a, av, /[-+]/); split(b, bv, /[-+]/)
    n = split(av[1], x, "."); m = split(bv[1], y, ".")
    if (m > n) n = m
    for (i = 1; i <= n; i++) {
      xi = x[i] + 0; yi = y[i] + 0
      if (xi > yi) { print 1; exit }
      if (xi < yi) { print 0; exit }
    }
    print 0
  }'
}

# The version already installed, from the app's Info.plist or its binary.
installed_version() {
  plist=
  case "$os" in
    darwin)
      for dir in /Applications "$HOME/Applications"; do
        [ -f "$dir/loom.app/Contents/Info.plist" ] || continue
        plist=$dir/loom.app/Contents/Info.plist
        break
      done
      [ -n "$plist" ] || return 0
      # plutil and defaults are the Mac tools. The plist is also XML, and
      # the key sits on its own line, which is how nsh writes it.
      if command -v plutil >/dev/null 2>&1; then
        plutil -extract CFBundleShortVersionString raw "$plist" 2>/dev/null && return 0
      fi
      awk '
        /<key>CFBundleShortVersionString<\/key>/ { want = 1; next }
        want && /<string>/ {
          sub(/.*<string>/, "")
          sub(/<\/string>.*/, "")
          print
          exit
        }
      ' "$plist"
      ;;
    *)
      exe=$HOME/.local/opt/loom/loom
      [ "$os" = windows ] && exe=$HOME/.local/opt/loom/loom.exe
      [ -x "$exe" ] || return 0
      "$exe" --version 2>/dev/null | awk '{ print $NF; exit }'
      ;;
  esac
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# curl's own error has to reach the caller. Swallowing it made a network
# failure look like a release with no manifest, and that fell through to
# v0.0.1.
get() { curl -fsSL "$@"; }

# v0.0.1 predates the manifest. The zip published with that release.
legacy_sum=1f8093b7580fcb8a49b2367205d1ed20cb618618354094da1f592048cbdba7ae

# 0 the manifest was fetched, 1 the release has none (a 404), 2 the fetch
# failed for some other reason. A network failure is not a missing
# manifest: treating it as one installed v0.0.1.
manifest_of() {
  tag=$1
  if [ "$tag" = latest ]; then
    url="https://github.com/$repository/releases/latest/download/latest.json"
  else
    url="https://github.com/$repository/releases/download/v${tag#v}/latest.json"
  fi
  err=$tmp/manifest.err
  if curl -fsSL -o "$tmp/latest.json" "$url" 2>"$err"; then
    return 0
  fi
  if grep -q '(22)' "$err"; then
    return 1
  fi
  cat "$err" >&2
  return 2
}

# Pull one string field out of the one-line, or pretty, manifest. python is
# used when it is there; the fallback is the field nsh writes, which has no
# escaped quotes.
json_get() {
  file=$1
  key=$2
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$file" "$key" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
key = sys.argv[2]
cur = data
for part in key.split("."):
    if not isinstance(cur, dict) or part not in cur:
        sys.exit(0)
    cur = cur[part]
if cur is None:
    sys.exit(0)
print(cur)
PY
    return
  fi
  # "macos-aarch64": { "url": "...", "sha256": "...", "size": N }
  if [ "$key" = version ]; then
    sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$file" | head -1
    return
  fi
  field=${key##*.}
  sed -n "/\"$platform\"/,/}/p" "$file" | sed -n "s/.*\"$field\"[[:space:]]*:[[:space:]]*\"\\{0,1\\}\\([^,\"}]*\\)\"\\{0,1\\}.*/\\1/p" | head -1
}

if [ -n "$requested" ]; then
  tag=v${requested#v}
else
  tag=latest
fi

version=
asset_url=
asset_sum=
asset_file=
legacy=

manifest_status=0
manifest_of "$tag" || manifest_status=$?
if [ "$manifest_status" -eq 2 ]; then
  die "could not download the release manifest; the network failed, so nothing was installed"
fi
if [ "$manifest_status" -eq 0 ]; then
  version=$(json_get "$tmp/latest.json" version)
  [ -n "$version" ] || die "latest.json has no version"
  asset_url=$(json_get "$tmp/latest.json" "platforms.$platform.url")
  asset_sum=$(json_get "$tmp/latest.json" "platforms.$platform.sha256")
  [ -n "$asset_url" ] && [ -n "$asset_sum" ] || die "the newest release has no build for $platform"
  case "$asset_url" in
    https://*) ;;
    *) die "latest.json names $asset_url, which is not an https URL" ;;
  esac
  asset_file=${asset_url##*/}
else
  # The release answered 404. Only v0.0.1 was published without a manifest,
  # and only for the Apple silicon Mac that release was built on. A newer
  # tag, or `latest` once a manifest exists, does not fall back to it.
  [ "$tag" = v0.0.1 ] || die "release $tag has no latest.json"
  [ "$platform" = macos-aarch64 ] || die "v0.0.1 was built for Apple silicon only; a later release carries $platform"
  version=0.0.1
  asset_file=loom-0.0.1-macos.zip
  asset_url="https://github.com/$repository/releases/download/v0.0.1/$asset_file"
  asset_sum=$legacy_sum
  legacy=1
fi

# The command a terminal runs. On a Mac that is the daemon the app ships,
# not the window. A link to Contents/MacOS/loom is the window, and macOS
# kills it when a shell starts it with arguments.
place_command() {
  case "$os" in
    darwin)
      app=
      for dir in /Applications "$HOME/Applications"; do
        [ -f "$dir/loom.app/Contents/Resources/nsh/assets/bin/loom" ] || continue
        app=$dir/loom.app
        break
      done
      [ -n "$app" ] || return 1
      mkdir -p "$bin"
      # A link here is the window. cp follows it and would overwrite the
      # window, so the link goes first.
      rm -f "$bin/loom"
      cp "$app/Contents/Resources/nsh/assets/bin/loom" "$bin/loom"
      chmod 755 "$bin/loom"
      ;;
    *)
      return 1
      ;;
  esac
}

have=$(installed_version || true)
if [ -z "$requested" ] && [ -n "$have" ] && [ "$(newer "$version" "$have")" != 1 ]; then
  # The app may already be current while the command still points at the
  # window. That link is what a shell kills. Repair it without downloading.
  if [ "$os" = darwin ]; then
    place_command || die "could not put the loom command on PATH"
  fi
  say "loom $have is current"
  [ -n "$check" ] && exit 0
  exit 0
fi
if [ -n "$check" ]; then
  if [ -n "$have" ]; then
    say "loom $version is out (you have $have)"
  else
    say "loom $version is out"
  fi
  say "$asset_url"
  exit 0
fi

say "downloading loom $version ($asset_file)"
get -o "$tmp/$asset_file" "$asset_url" || die "could not download $asset_url"
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp/$asset_file" | cut -d' ' -f1)
else
  got=$(shasum -a 256 "$tmp/$asset_file" | cut -d' ' -f1)
fi
if [ "$got" != "$asset_sum" ]; then
  if [ -n "$legacy" ]; then
    # The recorded sum is wrong, or the asset changed. Refuse it rather
    # than install bytes this script did not expect. Print the sum so the
    # record can be corrected.
    die "$asset_file checksum is $got, this script expected $asset_sum"
  fi
  die "$asset_file does not match the checksum in latest.json"
fi

mkdir -p "$bin"
case "$os" in
  darwin)
    apps=/Applications
    if [ ! -w "$apps" ]; then
      apps=$HOME/Applications
      mkdir -p "$apps"
    fi
    rm -rf "$tmp/unpacked"
    mkdir -p "$tmp/unpacked"
    if [ "${asset_file##*.}" = zip ]; then
      ditto -x -k "$tmp/$asset_file" "$tmp/unpacked"
    else
      tar -xzf "$tmp/$asset_file" -C "$tmp/unpacked"
    fi
    [ -d "$tmp/unpacked/loom.app" ] || die "$asset_file holds no loom.app"
    # Beside the old one first: a move that fails leaves the old app.
    rm -rf "$apps/.loom.app.new"
    mv "$tmp/unpacked/loom.app" "$apps/.loom.app.new"
    if [ -d "$apps/loom.app" ]; then
      rm -rf "$apps/loom.app.old"
      mv "$apps/loom.app" "$apps/loom.app.old"
    fi
    if ! mv "$apps/.loom.app.new" "$apps/loom.app"; then
      [ ! -d "$apps/loom.app.old" ] || mv "$apps/loom.app.old" "$apps/loom.app"
      die "could not replace $apps/loom.app"
    fi
    rm -rf "$apps/loom.app.old"
    place_command || die "the app shipped no loom command"
    say "installed $apps/loom.app"
    ;;
  linux|windows)
    dest=$HOME/.local/opt/loom
    rm -rf "$tmp/unpacked" "$dest.new"
    mkdir -p "$tmp/unpacked"
    case "$asset_file" in
      *.zip) unzip -q "$tmp/$asset_file" -d "$tmp/unpacked" ;;
      *) tar -xzf "$tmp/$asset_file" -C "$tmp/unpacked" ;;
    esac
    # nsh names the directory after the app: loom/loom, or loom/loom.exe.
    inner=$tmp/unpacked/loom
    [ -d "$inner" ] || die "$asset_file holds no loom directory"
    if [ "$os" = windows ]; then
      [ -f "$inner/loom.exe" ] || die "$asset_file holds no loom.exe"
    else
      [ -f "$inner/loom" ] || die "$asset_file holds no loom"
    fi
    mkdir -p "$(dirname "$dest")"
    mv "$inner" "$dest.new"
    rm -rf "$dest.old"
    [ ! -e "$dest" ] || mv "$dest" "$dest.old"
    if ! mv "$dest.new" "$dest"; then
      [ ! -e "$dest.old" ] || mv "$dest.old" "$dest"
      die "could not replace $dest"
    fi
    rm -rf "$dest.old"
    if [ "$os" = windows ]; then
      ln -sfn "$dest/loom.exe" "$bin/loom"
    else
      ln -sfn "$dest/loom" "$bin/loom"
    fi
    say "installed $dest"
    ;;
esac

say "installed $bin/loom"
case ":$PATH:" in
  *":$bin:"*) ;;
  *) say "add $bin to your PATH to run loom from a terminal" ;;
esac
if [ "$os" = darwin ]; then
  say "open it: open -a loom"
else
  say "run it: loom"
fi
