param([string]$as = '')
$ErrorActionPreference = 'Continue'
$PSNativeCommandUseErrorActionPreference = $false
$id = '200-0K.InstantSlideshow'
$root = "$env:LOCALAPPDATA\Microsoft\WinGet"
$yes = '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity'
$it = '--product-code', "${id}__DefaultSource", '--accept-source-agreements', '--disable-interactivity'
function Say($x) { Write-Output "`n=== $as $x" }
function W { Write-Output "> winget $args"; & winget @args 2>&1 | Where-Object { "$_" -match '\w' -and "$_" -notmatch '█|▒|licensed to you|not responsible|xtract|Starting package|Downloading|verified installer' } | ForEach-Object { "  $_" }; "  exit 0x{0:X8}" -f $LASTEXITCODE }
function Look {
  Get-ChildItem "$root\Links" -Force -ErrorAction Ignore | ForEach-Object { "  link $($_.Name)" }
  $path = [Environment]::GetEnvironmentVariable('Path', 'User')
  $path -split ';' | Where-Object { $_ -match 'WinGet' } | ForEach-Object { "  PATH $($_.Substring($root.Length))" }
  $env:Path = $path + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
  $c = Get-Command instant-slideshow -ErrorAction Ignore
  if ($c) { "  command: $($c.Source.Substring($root.Length)) $(& $c.Source --version | Out-String)".Trim() } else { '  no command' }
  "  files left: $((Get-ChildItem "$root\Packages\$id*" -Recurse -File -ErrorAction Ignore | Measure-Object).Count)"
}
if (!$as) {
  foreach ($v in '2.1.0', '2.2.0') { bash packaging/winget.sh $v path; if ($LASTEXITCODE) { exit 1 } }
  Copy-Item -Recurse path linked; Copy-Item -Recurse path fresh
  foreach ($v in '2.1.0', '2.2.0') {
    $f = "linked\$v\$id.installer.yaml"; (Get-Content $f) -notmatch 'ArchiveBinaries' | Set-Content $f
    $f = "fresh\$v\$id.installer.yaml"; (Get-Content $f) -replace '^(ArchiveBinaries.*)$', "`$1`nUpgradeBehavior: uninstallPrevious" | Set-Content $f
  }
  W settings --enable LocalManifestFiles
  W validate --manifest fresh\2.2.0
}
$who = if ($as) { $as } else { 'admin' }
whoami /priv | Select-String 'SymbolicLink' | ForEach-Object { "  $_" }
winget list --accept-source-agreements --disable-interactivity | Out-Null
foreach ($m in 'path', 'fresh', 'linked') {
  Say "($who) ${m}: install, update by winget, remove"
  W install --manifest $m\2.1.0 @yes; Look
  W upgrade --manifest $m\2.2.0 @yes; Look
  W uninstall @it; Look
}
if (!$as) {
  $out = "$env:RUNNER_TEMP\user.txt"
  runas /trustlevel:0x20000 "pwsh -NoProfile -Command cd '$PWD'; .github\try-winget.ps1 -as user *> '$out'; Set-Content '$out.done' 1"
  for ($i = 0; $i -lt 150 -and !(Test-Path "$out.done"); $i++) { Start-Sleep 2 }
  Get-Content $out
}
exit 0
