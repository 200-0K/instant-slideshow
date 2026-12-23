#!/usr/bin/env bash
# Publishes a version once it is on master (.github/workflows/ci.yml).
#
#   release.sh check          whether this commit is a new version to publish,
#                             as lines for $GITHUB_OUTPUT
#   release.sh publish FILE…  its page on GitHub, with these files
#
# The version is Cargo.toml's, and its notes are its section of CHANGELOG.md.
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n '/^version = "\(.*\)"$/{s//\1/p;q}' Cargo.toml)
tag=v$version

stop() {
  echo "::error::$1" >&2
  exit 1
}

changes() {
  awk -v heading="## $version" '$0 == heading { on = 1; next } /^## / { on = 0 } on' CHANGELOG.md
}

check() {
  grep -q '[^[:space:]]' <<< "$(changes)" || stop "CHANGELOG.md has no notes under \"## $version\", the version in Cargo.toml"
  local release=false there
  case $GITHUB_REF in
    "refs/tags/$tag") release=true ;;
    refs/tags/*) stop "the tag ${GITHUB_REF#refs/tags/} is not of the version in Cargo.toml, $version" ;;
    refs/heads/master)
      there=$(git ls-remote --tags origin "refs/tags/$tag")
      [ -n "$there" ] || release=true
      ;;
  esac
  echo "release=$release"
}

page() {
  changes
  cat <<END
## Download

Have 2.1.0 or newer? Press **Update** on the start screen.

| System | File | To start |
| --- | --- | --- |
| Windows 10 or 11, 64-bit | \`instant-slideshow-windows-x86_64.zip\` | Unzip it and run \`instant-slideshow.exe\` |
| Linux, x86-64 | \`instant-slideshow-linux-x86_64.tar.gz\` | Unpack it and run \`./instant-slideshow\` |

If you have 2.0.0, replace its folder with the new one. Your settings and recent slideshows stay.

The app isn't code-signed, so Windows may say "Windows protected your PC". Click **More info**, then **Run anyway**. On Linux, videos need libmpv ([how to install it](https://github.com/200-0K/instant-slideshow/blob/$tag/docs/USAGE.md#installing)).

\`libmpv-source.tar\` is the source of the video player in the Windows zip. You don't need it to use the app.
END
}

publish() {
  local draft
  draft=$(gh release view "$tag" --json isDraft --jq .isDraft 2> /dev/null || echo none)
  case $draft:$GITHUB_REF in
    # It stays a draft, which nobody sees, until every file is there.
    none:*) page | gh release create "$tag" "$@" --target "$GITHUB_SHA" --title "Instant Slideshow $version" --notes-file - ;;
    # Published by hand on GitHub, which made the tag this run is for.
    false:refs/tags/*) gh release upload "$tag" "$@" --clobber ;;
    false:*) echo "$tag was published by hand meanwhile: its own run adds the files" ;;
    *) stop "there is a draft of $tag already: publish or delete it on GitHub" ;;
  esac
}

"$@"
