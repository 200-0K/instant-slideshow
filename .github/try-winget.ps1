$ErrorActionPreference = 'Continue'
$PSNativeCommandUseErrorActionPreference = $false
$id = '200-0K.InstantSlideshow'
$t = $env:RUNNER_TEMP
$root = "$env:LOCALAPPDATA\Microsoft\WinGet"
function Say($x) { Write-Host "`n=== $x" }
function W { Write-Host "> winget $args"; & winget @args 2>&1 | Where-Object { "$_" -match '\w' -and "$_" -notmatch '█|▒' } | ForEach-Object { Write-Host "  $_" }; Write-Host ("  exit 0x{0:X8}" -f $LASTEXITCODE) }
function Run($exe, $a, $s) {
  $p = Start-Process $exe $a -PassThru -NoNewWindow -RedirectStandardOutput "$t\o.txt" -RedirectStandardError "$t\e.txt"
  if (!$p.WaitForExit($s * 1000)) { $p.Kill(); Write-Host "  still running after $s s: ended" }
  Get-Content "$t\o.txt", "$t\e.txt" | Where-Object { $_ -match '\S' } | ForEach-Object { Write-Host "  | $_" }
}
function Look($video) {
  Get-ChildItem "$root\Links" -Force -ErrorAction Ignore | ForEach-Object { Write-Host "  link $($_.Name) -> $($_.Target)" }
  Get-ChildItem "$root\Packages" -Recurse -ErrorAction Ignore | Where-Object { !$_.PSIsContainer } | ForEach-Object { Write-Host "  file $($_.FullName.Substring($root.Length)) $($_.Length)" }
  $path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
  $path -split ';' | Where-Object { $_ -match 'WinGet' } | ForEach-Object { Write-Host "  PATH $_" }
  Get-ChildItem "$env:APPDATA\Microsoft\Windows\Start Menu", "$env:ProgramData\Microsoft\Windows\Start Menu" -Recurse -Filter '*lideshow*' | ForEach-Object { Write-Host "  start menu $($_.FullName)" }
  $env:Path = $path
  $c = Get-Command instant-slideshow -ErrorAction Ignore
  Write-Host "  command: $($c.Source)"
  if (!$c) { return }
  Run $c.Source '--version' 20
  if ($video) {
    # Software OpenGL beside the program, however it is started.
    $dirs = @((Split-Path $c.Source), "$root\Packages\${id}__DefaultSource\instant-slideshow-windows-x86_64") | Select-Object -Unique
    $dirs | ForEach-Object { Copy-Item "$t\mesa\*.dll" $_ }
    $env:RUST_LOG = 'info'
    Run $c.Source "--bench startup `"$PWD\tests\fixtures\video\b_1280x720.mp4`"" 60
    $dirs | ForEach-Object { Remove-Item "$_\opengl32.dll", "$_\libgallium_wgl.dll" }
  }
}
function SelfUpdate {
  Copy-Item "$t\new\instant-slideshow-windows-x86_64\*" "$root\Packages\${id}__DefaultSource\instant-slideshow-windows-x86_64" -Force
  Write-Host '  the app updated itself to 2.2.0'
}
Invoke-WebRequest https://github.com/200-0K/instant-slideshow/releases/download/v2.2.0/instant-slideshow-windows-x86_64.zip -OutFile "$t\new.zip"
Expand-Archive "$t\new.zip" "$t\new"
foreach ($v in '2.1.0', '2.2.0') { bash packaging/winget.sh $v m }
Copy-Item -Recurse m linked
foreach ($v in '2.1.0', '2.2.0') { $f = "linked\$v\$id.installer.yaml"; (Get-Content $f) -notmatch 'ArchiveBinaries' | Set-Content $f }
W settings --enable LocalManifestFiles
W source remove msstore
$yes = '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity'
$it = '--product-code', "${id}__DefaultSource", '--accept-source-agreements', '--disable-interactivity'
function Clean {
  winget uninstall @it --force --purge *> $null
  Remove-Item -Recurse -Force "$root\Packages\$id*" -ErrorAction Ignore
  Remove-Item "$root\Links\instant*" -ErrorAction Ignore
  $path = [Environment]::GetEnvironmentVariable('Path', 'User') -split ';' | Where-Object { $_ -and $_ -notmatch 'WinGet.Packages' }
  [Environment]::SetEnvironmentVariable('Path', ($path -join ';'), 'User')
  Get-ChildItem HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall -ErrorAction Ignore | Where-Object { $_.Name -match 'Slideshow' } | ForEach-Object { Write-Host "  still registered: $($_.Name)"; Remove-Item $_.PSPath -Recurse }
}
foreach ($m in 'm', 'linked') {
  Say "${m}: install, update by winget, remove"
  Clean; W install --manifest $m\2.1.0 @yes; Look
  W upgrade --manifest $m\2.2.0 @yes; Look
  W uninstall @it; Look
  Say "${m}: install 2.1.0, then 2.2.0 over it"
  Clean; W install --manifest $m\2.1.0 @yes; W install --manifest $m\2.2.0 @yes; Look
  Say "${m}: it updates itself, winget removes it"
  Clean; W install --manifest $m\2.1.0 @yes; SelfUpdate; W uninstall @it; Look
  W uninstall @it --force; Look
  Say "${m}: it updates itself, then winget updates it"
  Clean; W install --manifest $m\2.1.0 @yes; SelfUpdate
  W upgrade --manifest $m\2.2.0 @yes; Look
  W upgrade --manifest $m\2.2.0 @yes --force; Look
}
Clean
exit 0
