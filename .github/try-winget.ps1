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
Invoke-WebRequest https://github.com/pal1000/mesa-dist-win/releases/download/26.3.1/mesa3d-26.3.1-release-msvc.7z -OutFile "$t\mesa.7z"
if ((Get-FileHash "$t\mesa.7z").Hash -ne '64e84cf13d67dd354640bf443ed0445e6a83afd06a5729f0750b3744d633b3f1') { throw 'mesa' }
7z e "-o$t\mesa" "$t\mesa.7z" x64/opengl32.dll x64/libgallium_wgl.dll | Out-Null
$env:GALLIUM_DRIVER = 'llvmpipe'
Invoke-WebRequest https://github.com/200-0K/instant-slideshow/releases/download/v2.2.0/instant-slideshow-windows-x86_64.zip -OutFile "$t\new.zip"
Expand-Archive "$t\new.zip" "$t\new"
foreach ($v in '2.1.0', '2.2.0') { bash packaging/winget.sh $v m }
Copy-Item -Recurse m\2.1.0 linked
(Get-Content "linked\$id.installer.yaml") -notmatch 'ArchiveBinaries' | Set-Content "linked\$id.installer.yaml"
$old = 'm\2.1.0'; $new = 'm\2.2.0'
Say 'winget'; W --version; W settings --enable LocalManifestFiles
W validate --manifest $new
$yes = '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity'
Say 'started through a link'
W install --manifest linked @yes; Look $true
W uninstall --id $id --disable-interactivity
Say 'its folder on the PATH'
W install --manifest $old @yes; Look $true; W list --id $id
W uninstall --id $id --disable-interactivity; Look
Say 'winget updates it'
W install --manifest $old @yes; W upgrade --manifest $new @yes; Look; W list --id $id
W uninstall --id $id --disable-interactivity; Look
Say 'it updates itself, winget removes it'
W install --manifest $old @yes; SelfUpdate; W list --id $id
W uninstall --id $id --disable-interactivity; Look
W uninstall --id $id --force --disable-interactivity; Look
Say 'it updates itself, then winget updates it'
W install --manifest $old @yes; SelfUpdate
W upgrade --manifest $new @yes; Look; W list --id $id
W upgrade --manifest $new --force @yes; Look
W uninstall --id $id --force --disable-interactivity; Look
exit 0
