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
foreach ($v in '2.1.0', '2.2.0') { bash packaging/winget.sh $v m; if ($LASTEXITCODE) { exit 1 } }
Get-Content m\2.2.0\*
W settings --enable LocalManifestFiles
W validate --manifest m\2.2.0
winget list --accept-source-agreements --disable-interactivity | Out-Null
Say 'install'
W install --manifest m\2.2.0 @yes; Look
W uninstall @it; Look
Say 'the app updates itself, then winget updates it'
W install --manifest m\2.1.0 @yes; Look
Invoke-WebRequest https://github.com/200-0K/instant-slideshow/releases/download/v2.2.0/instant-slideshow-windows-x86_64.zip -OutFile new.zip
Expand-Archive new.zip new
Copy-Item new\instant-slideshow-windows-x86_64\* "$root\Packages\${id}__DefaultSource\instant-slideshow-windows-x86_64" -Force
Look
W upgrade --manifest m\2.2.0 @yes; Look
W uninstall @it; Look
Get-ChildItem "$root\Packages" -Recurse | ForEach-Object { "  left: $($_.FullName)" }
Say 'how to submit'
W install --id Microsoft.WingetCreate -e --source winget @yes
$env:Path += ";$env:LOCALAPPDATA\Microsoft\WindowsApps;$root\Links"
wingetcreate submit --help 2>&1 | ForEach-Object { "  $_" }
exit 0
