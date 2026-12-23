#!/usr/bin/env bash
# Try `ferrocord update` for real: build this version and a copy that calls
# itself 99.0.0, serve that from a stand-in for GitHub, and update with the proxy
# running. The unit tests can't: they have no second version and no proxy.
#
# It starts and stops Ferrocord's proxy, so it won't run while one is running.
# CI runs it on Windows, Linux and macOS.
set -euo pipefail
cd "$(dirname "$0")/.."

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\033[36m==> %s\033[0m\n' "$*"; }
answers() { curl -fs -o /dev/null http://127.0.0.1:47380/proxy.pac; }

case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) build=windows-x64.zip exe=.exe overlay=ferrocord_ui.dll ;;
    Linux) build=linux-x64.tar.gz exe='' overlay=libferrocord_ui.so ;;
    Darwin) build=macos-arm64.tar.gz exe='' overlay='' ;;
    *) die "unsupported OS: $(uname -s)" ;;
esac
files=("ferrocord$exe" "ferrocordw$exe" $overlay)
python=$(command -v python3 || command -v python) || die "needs Python"
! answers || die "Ferrocord is running; this test would stop it"

work=$(mktemp -d)
app="$work/app"
name=ferrocord-v99.0.0
server=
finish() {
    [[ -z "$server" ]] || kill "$server" 2>/dev/null || true
    # The only proxy there can be is ours: see above.
    if [[ -n "$exe" ]]; then taskkill //F //IM ferrocord.exe; else pkill -x ferrocord; fi > /dev/null 2>&1 || true
    sleep 1
    rm -rf "$work" || true
}
trap finish EXIT

build() { # source folder, where to put the programs
    CARGO_TARGET_DIR="$PWD/target" cargo build --manifest-path "$1/Cargo.toml" -p ferrocord
    [[ -z "$overlay" ]] || CARGO_TARGET_DIR="$PWD/target" cargo build --manifest-path "$1/Cargo.toml" -p ferrocord-ui
    mkdir -p "$2"
    for file in "${files[@]}"; do cp "target/debug/$file" "$2/"; done
    cp README.md LICENSE "$2/"
}

step "building this version"
build . "$app"
old=$("$app/ferrocord$exe" --version)

step "building 99.0.0"
mkdir "$work/source"
cp -r Cargo.toml Cargo.lock crates README.md LICENSE "$work/source/"
version=${old#ferrocord }
for manifest in "$work"/source/crates/*/Cargo.toml; do
    sed "s/version = \"$version\"/version = \"99.0.0\"/" "$manifest" > "$work/manifest"
    mv "$work/manifest" "$manifest"
done
build "$work/source" "$work/site/$name"

step "packing it as release.sh does"
cd "$work/site"
if [[ -n "$exe" ]]; then
    /c/Windows/System32/tar.exe -a -c -f file.zip "$name"
    mv file.zip file
else
    tar -czf file "$name"
fi
cat > "$work/serve.py" <<'PY'
import hashlib, http.server, json, sys
name = sys.argv[1]
data = open("file", "rb").read()
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), http.server.SimpleHTTPRequestHandler)
url = "http://127.0.0.1:%d/" % server.server_port
for listing, digest in (("good", hashlib.sha256(data).hexdigest()), ("bad", "0" * 64)):
    asset = {"name": name, "size": len(data), "digest": "sha256:" + digest,
             "browser_download_url": url + "file"}
    json.dump({"tag_name": "v99.0.0", "assets": [asset]}, open(listing, "w"))
open("url", "w").write(url)
server.serve_forever()
PY
"$python" ../serve.py "$name-$build" 2>/dev/null &
server=$!
for _ in $(seq 50); do [[ -s url ]] && break; sleep 0.2; done
url=$(cat url)

# A home of its own, so no real settings are read or written. (Windows looks the
# folder up some other way, and uses the real one.)
if [[ -z "$exe" ]]; then
    mkdir "$work/home"
    export HOME="$work/home"
    unset XDG_CONFIG_HOME XDG_RUNTIME_DIR
fi

installed() { # version, folder its files come from
    [[ "$("$app/ferrocord$exe" --version)" == "ferrocord $1" ]] || die "not $1"
    for file in "${files[@]}"; do cmp "$app/$file" "$2/$file" || die "$file isn't from $1"; done
    answers || die "the proxy isn't running"
}

step "starting the proxy"
cp -r "$app" "$work/before"
"$app/ferrocordw$exe" background
for _ in $(seq 50); do answers && break; sleep 0.2; done
installed "$version" "$work/before"

step "a damaged download changes nothing"
if FERROCORD_UPDATE_URL="${url}bad" "$app/ferrocord$exe" update; then die "it was installed"; fi
installed "$version" "$work/before"

step "updating"
FERROCORD_UPDATE_URL="${url}good" "$app/ferrocord$exe" update
installed 99.0.0 "$work/site/$name"
if [[ "$(uname -s)" == Darwin ]]; then
    ! xattr -p com.apple.quarantine "$app/ferrocord" 2>/dev/null || die "macOS would block it"
fi

step "the old files are removed"
# On Windows by the new proxy, once the updater has let go of its own exe.
for _ in $(seq 30); do [[ -e "$app/.ferrocord-update" ]] || break; sleep 1; done
[[ ! -e "$app/.ferrocord-update" ]] || die "$(ls -AR "$app/.ferrocord-update")"

step "nothing more to do"
FERROCORD_UPDATE_URL="${url}good" "$app/ferrocord$exe" update | grep "up to date"
echo "ok"
