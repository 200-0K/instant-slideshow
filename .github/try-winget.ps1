$PSNativeCommandUseErrorActionPreference = $false
$id = '200-0K.InstantSlideshow'
$env:WINGET_DISABLE_INTERACTIVITY = '1'
function Say($t) { Write-Host "`n=== $t" }
function W { Write-Host "> winget $args"; & winget @args 2>&1 | Where-Object { "$_" -match '\w' -and "$_" -notmatch '█|▒' } | ForEach-Object { Write-Host "  $_" }; Write-Host ("  exit 0x{0:X8}" -f $LASTEXITCODE) }
function Manifest($version, $sha, $schema, $depends) {
  $d = "$env:RUNNER_TEMP\m\$schema-$depends\$version"; New-Item -ItemType Directory -Force $d | Out-Null
  $extra = if ($depends) { "ArchiveBinariesDependOnPath: true`n" } else { '' }
  Set-Content "$d\$id.yaml" "PackageIdentifier: $id`nPackageVersion: $version`nDefaultLocale: en-US`nManifestType: version`nManifestVersion: $schema`n"
  Set-Content "$d\$id.locale.en-US.yaml" "PackageIdentifier: $id`nPackageVersion: $version`nPackageLocale: en-US`nPublisher: 200-0K`nPackageName: Instant Slideshow`nLicense: GPL-3.0-or-later`nShortDescription: Plays the photos, GIFs and videos of any folder`nManifestType: defaultLocale`nManifestVersion: $schema`n"
  Set-Content "$d\$id.installer.yaml" "PackageIdentifier: $id`nPackageVersion: $version`nInstallerType: zip`nNestedInstallerType: portable`nNestedInstallerFiles:`n- RelativeFilePath: instant-slideshow-windows-x86_64\instant-slideshow.exe`n  PortableCommandAlias: instant-slideshow`n${extra}Installers:`n- Architecture: x64`n  InstallerUrl: https://github.com/200-0K/instant-slideshow/releases/download/v$version/instant-slideshow-windows-x86_64.zip`n  InstallerSha256: $sha`nManifestType: installer`nManifestVersion: $schema`n"
  $d
}
$shas = @{}
foreach ($v in '2.0.0', '2.1.0') {
  Invoke-WebRequest "https://github.com/200-0K/instant-slideshow/releases/download/v$v/instant-slideshow-windows-x86_64.zip" -OutFile "$env:RUNNER_TEMP\$v.zip"
  $shas[$v] = (Get-FileHash "$env:RUNNER_TEMP\$v.zip").Hash
}
function Look {
  $root = "$env:LOCALAPPDATA\Microsoft\WinGet"
  foreach ($r in $root, "$env:ProgramFiles\WinGet") {
    Get-ChildItem "$r\Links" -Force -ErrorAction Ignore | ForEach-Object { Write-Host "  link $($_.FullName) -> $($_.Target)" }
    Get-ChildItem "$r\Packages" -Recurse -ErrorAction Ignore | Where-Object { !$_.PSIsContainer } | ForEach-Object { Write-Host "  file $($_.FullName) $($_.Length)" }
  }
  $path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
  $path -split ';' | Where-Object { $_ -match 'WinGet' } | ForEach-Object { Write-Host "  PATH $_" }
  Get-ChildItem "$env:APPDATA\Microsoft\Windows\Start Menu", "$env:ProgramData\Microsoft\Windows\Start Menu" -Recurse -Filter '*lideshow*' | ForEach-Object { Write-Host "  start menu $($_.FullName)" }
  $env:Path = $path
  $c = Get-Command instant-slideshow -ErrorAction Ignore
  Write-Host "  command: $($c.Source)"
  if ($c) { Write-Host "  says: $(& $c.Source --version | Out-String)" }
}
function Exe { Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages", "$env:ProgramFiles\WinGet\Packages" -Recurse -Filter instant-slideshow.exe -ErrorAction Ignore | Select-Object -First 1 }
# What the app's own update does: the new files in the old ones' places.
function SelfUpdate($v) {
  $x = "$env:RUNNER_TEMP\new-$v"; Expand-Archive "$env:RUNNER_TEMP\$v.zip" $x -Force
  Copy-Item "$x\instant-slideshow-windows-x86_64\*" (Exe).Directory.FullName -Force
  Write-Host "  the app updated itself to $v"
}
Say 'winget'; W --version; W settings --enable LocalManifestFiles
Say 'schema versions'
foreach ($s in '1.9.0', '1.10.0', '1.12.0', '1.28.0') { Write-Host "-- $s"; W validate --manifest (Manifest '2.1.0' $shas['2.1.0'] $s $true) }
$yes = '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity'
foreach ($depends in $false, $true) {
  $old = Manifest '2.0.0' $shas['2.0.0'] '1.10.0' $depends; $new = Manifest '2.1.0' $shas['2.1.0'] '1.10.0' $depends
  Say "ArchiveBinariesDependOnPath ${depends}: install, then remove"
  W install --manifest $old @yes; Look
  W list --id $id
  W uninstall --id $id --disable-interactivity; Look
  Say "ArchiveBinariesDependOnPath ${depends}: an update by winget"
  W install --manifest $old @yes; W upgrade --manifest $new @yes; Look
  W uninstall --id $id --disable-interactivity
  Say "ArchiveBinariesDependOnPath ${depends}: the app updates itself, then winget removes it"
  W install --manifest $old @yes; SelfUpdate '2.1.0'; W list --id $id
  W uninstall --id $id --disable-interactivity; Look
  W uninstall --id $id --force --disable-interactivity; Look
  Say "ArchiveBinariesDependOnPath ${depends}: the app updates itself, then winget updates it"
  W install --manifest $old @yes; SelfUpdate '2.1.0'
  W upgrade --manifest $new @yes; Look
  W uninstall --id $id --force --disable-interactivity
}
exit 0
