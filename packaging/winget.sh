#!/usr/bin/env bash
# The files that put a published version on winget, Windows' package manager,
# into the folder DIR/VERSION.  docs/BUILDING.md says what to do with them.
#
#   winget.sh VERSION DIR
set -euo pipefail

version=$1
to=$2/$version
id=200-0K.InstantSlideshow
schema=1.10.0
repo=https://github.com/200-0K/instant-slideshow
package=instant-slideshow-windows-x86_64
url=$repo/releases/download/v$version/$package.zip

sha256=$(curl -fsSL --retry 3 "$url" | sha256sum | cut -d ' ' -f 1 | tr '[:lower:]' '[:upper:]')
mkdir -p "$to"

# file SUFFIX KIND: a file of the package, whose fields come from stdin.
file() {
  {
    echo "# yaml-language-server: \$schema=https://aka.ms/winget-manifest.$2.$schema.schema.json"
    echo
    echo "PackageIdentifier: $id"
    echo "PackageVersion: $version"
    cat
    echo "ManifestType: $2"
    echo "ManifestVersion: $schema"
  } > "$to/$id$1.yaml"
}

file "" version << END
DefaultLocale: en-US
END

# Started through a link elsewhere, the program would not find the libmpv
# beside it: its folder goes on the PATH instead.  An update over an older
# version takes it off the PATH again (winget 1.11), so that goes first.
file .installer installer << END
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
- RelativeFilePath: $package\\instant-slideshow.exe
  PortableCommandAlias: instant-slideshow
ArchiveBinariesDependOnPath: true
UpgradeBehavior: uninstallPrevious
Installers:
- Architecture: x64
  InstallerUrl: $url
  InstallerSha256: $sha256
END

file .locale.en-US defaultLocale << END
PackageLocale: en-US
Publisher: 200-0K
PublisherUrl: https://github.com/200-0K
PublisherSupportUrl: $repo/issues
PackageName: Instant Slideshow
PackageUrl: $repo
License: GPL-3.0-or-later
LicenseUrl: $repo/blob/v$version/LICENSE
ShortDescription: Plays the photos, GIFs and videos of any folder as a slideshow
Description: |-
  Point it at a folder and it plays: photos, GIFs, videos and PDFs in one slideshow, shuffled without repeats or in order. It shows the first picture while a big folder is still being read, remembers where you stopped, deletes to the Recycle Bin with undo, and plays on your phone over Wi-Fi.
  Start it with "instant-slideshow" in a new terminal.
Moniker: instant-slideshow
Tags:
- gif
- heic
- image-viewer
- pdf
- photos
- psd
- slideshow
- video
ReleaseNotesUrl: $repo/releases/tag/v$version
END
