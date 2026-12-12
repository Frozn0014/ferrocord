#!/usr/bin/env bash
# Build, check and package a Ferrocord release; with --publish, also tag it and
# create a draft GitHub release. Run from Git Bash on Windows. The tag push starts
# the release workflow (.github/workflows/release.yml), which runs this script on a
# fresh runner, attaches its zip to the draft and publishes it.
#
#   scripts/release.sh                     build and package only
#   scripts/release.sh --publish           ...then tag and draft a prerelease
#   scripts/release.sh --publish --stable  ...as a normal release
#
# The version comes from crates/ferrocord/Cargo.toml. Without --publish it only
# builds dist/ferrocord-v<version>-windows-x64.zip (+ .sha256), so you can test
# the zip first. --publish also requires a clean main branch that matches
# origin/main; the release stays a draft (visible only to you) until the
# workflow has attached the zip and published it.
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
    [[ -f "$f" ]] || die "$f is missing; it has to ship in the zip"
done

if $publish; then
    [[ -z "$(git status --porcelain)" ]] || die "uncommitted changes; commit or stash them before publishing"
    [[ "$(git branch --show-current)" == main ]] || die "publish from main"
    git fetch --quiet origin
    [[ "$(git rev-parse HEAD)" == "$(git rev-parse origin/main)" ]] ||
        die "main isn't in sync with origin/main; push or pull first"
    [[ -z "$(git tag --list "$tag")" ]] || die "tag $tag already exists; bump the version in both Cargo.toml files"
fi

step "cargo fmt --check";     cargo fmt --check
step "cargo clippy";          cargo clippy --all-targets --locked -- -D warnings
step "cargo test";            cargo test --locked
step "cargo build --release"; cargo build --release --locked -p ferrocord

step "packaging $tag"
name="ferrocord-$tag"
zip="$name-windows-x64.zip"
rm -rf dist
mkdir -p "dist/$name"
cp target/release/ferrocord.exe target/release/ferrocordw.exe README.md LICENSE "dist/$name/"
# Git Bash has no `zip`; Windows' own tar (bsdtar) writes one, picked by the .zip name.
(cd dist && /c/Windows/System32/tar.exe -a -c -f "$zip" "$name")
(cd dist && sha256sum "$zip" > "$zip.sha256")
hash=$(cut -d' ' -f1 "dist/$zip.sha256")

echo
echo "Built dist/$zip"
echo "SHA-256: $hash"

if ! $publish; then
    echo
    echo "Test the zip, then rerun with --publish to tag and release it."
    exit 0
fi

notes="Download \`$zip\`, unzip it to a folder you'll keep, and double-click \`ferrocord.exe\`.

The SHA-256 is in \`$zip.sha256\`.

> Modifying the Discord client or its traffic breaks Discord's Terms of Service and can get your account limited or banned."

step "tag $tag";  git tag -a "$tag" -m "$tag"
step "push $tag"; git push origin "$tag"
step "gh release create --draft"
gh release create "$tag" --draft --title "$tag" --notes "$notes" --generate-notes "${prerelease[@]}"
printf '\n\033[32mDrafted %s\033[0m; the release workflow attaches the zip and publishes it (see the Actions tab)\n' "$tag"
