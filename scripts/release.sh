#!/usr/bin/env bash
# Build, check and package a Ferrocord release for this OS; with --publish, also
# tag it and create a draft GitHub release. Run --publish from Git Bash on Windows.
# The tag push starts the release workflow (.github/workflows/release.yml), which
# runs this script on fresh Windows, Linux and macOS runners, attaches each
# archive to the draft. You then publish the draft by hand on GitHub.
#
#   scripts/release.sh                     build and package only
#   scripts/release.sh --publish           ...then tag and draft a prerelease
#   scripts/release.sh --publish --stable  ...as a normal release
#
# The version comes from crates/ferrocord/Cargo.toml. Without --publish it only
# builds dist/ferrocord-v<version>-<os>-<arch>.zip|.tar.gz, so you can
# test it first. --publish also requires a clean main branch that matches
# origin/main; the release stays a draft (visible only to you) until you
# publish it on GitHub, once the workflow has attached all three builds.
set -euo pipefail
cd "$(dirname "$0")/.."

publish=false
prerelease=(--prerelease)
for arg in "$@"; do
    case "$arg" in
        --publish) publish=true ;;
        --stable) prerelease=() ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\033[36m==> %s\033[0m\n' "$*"; }

version=$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' crates/ferrocord/Cargo.toml | head -n1)
[[ -n "$version" ]] || die "no version found in crates/ferrocord/Cargo.toml"
tag="v$version"

for f in LICENSE README.md; do
    [[ -f "$f" ]] || die "$f is missing; it has to ship in the archive"
done

if $publish; then
    [[ -z "$(git status --porcelain)" ]] || die "uncommitted changes; commit or stash them before publishing"
    [[ "$(git branch --show-current)" == main ]] || die "publish from main"
    git fetch --quiet origin
    [[ "$(git rev-parse HEAD)" == "$(git rev-parse origin/main)" ]] ||
        die "main isn't in sync with origin/main; push or pull first"
    [[ -z "$(git tag --list "$tag")" ]] || die "tag $tag already exists; bump the version in both Cargo.toml files"
fi

case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) os=windows exe=.exe ;;
    Linux) os=linux exe= ;;
    Darwin) os=macos exe= ;;
    *) die "unsupported OS: $(uname -s)" ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x64 ;;
    arm64 | aarch64) arch=arm64 ;;
    *) die "unsupported CPU: $(uname -m)" ;;
esac

# CI checks formatting on Windows only; do the same.
if [[ $os == windows ]]; then step "cargo fmt --check"; cargo fmt --check; fi
step "cargo clippy";          cargo clippy --all-targets --locked -- -D warnings
step "cargo test";            cargo test --locked
step "cargo build --release"; cargo build --release --locked -p ferrocord
if [[ $os != macos ]]; then
    step "cargo build UI overlay"; cargo build --release --locked -p ferrocord-ui
fi

step "packaging $tag"
name="ferrocord-$tag"
rm -rf dist
mkdir -p "dist/$name"
cp "target/release/ferrocord$exe" "target/release/ferrocordw$exe" README.md LICENSE "dist/$name/"
if [[ $os == windows ]]; then
    cp target/release/ferrocord_ui.dll "dist/$name/"
    archive="$name-$os-$arch.zip"
    # Git Bash has no `zip`; Windows' own tar (bsdtar) writes one, picked by the .zip name.
    (cd dist && /c/Windows/System32/tar.exe -a -c -f "$archive" "$name")
else
    if [[ $os == linux ]]; then cp target/release/libferrocord_ui.so "dist/$name/"; fi
    archive="$name-$os-$arch.tar.gz"
    (cd dist && tar -czf "$archive" "$name")
fi

echo
echo "Built dist/$archive"

if ! $publish; then
    echo
    echo "Test it, then rerun with --publish to tag and release it."
    exit 0
fi

notes="**Windows:** download \`$name-windows-x64.zip\`, unzip it to a folder you'll keep, and double-click \`ferrocord.exe\`.

**Linux:** unpack \`$name-linux-x64.tar.gz\` to a folder you'll keep and run \`./ferrocord install\`.

**macOS (Apple silicon):** unpack \`$name-macos-arm64.tar.gz\` to a folder you'll keep, run \`xattr -d com.apple.quarantine ferrocord ferrocordw\` there, then \`./ferrocord install\`.

> Modifying the Discord client or its traffic breaks Discord's Terms of Service and can get your account limited or banned."

step "tag $tag";  git tag -a "$tag" -m "$tag"
step "push $tag"; git push origin "$tag"
step "gh release create --draft"
gh release create "$tag" --draft --title "$tag" --notes "$notes" --generate-notes "${prerelease[@]}"
printf '\n\033[32mDrafted %s\033[0m; the release workflow attaches the builds (see the Actions tab);\npublish the draft on GitHub once all three are attached\n' "$tag"
