# 실행: 프로젝트 루트에서 pwsh -File scripts/build-site.ps1 -ContactEmail <공개할 문의 주소>
# site/의 홈페이지와 정책 페이지에 문의 주소를 채워 target/site에 만듭니다. 주소는 저장소에 남기지 않습니다.
param([Parameter(Mandatory)][ValidatePattern('^[^@\s<>"]+@[^@\s<>"]+\.[^@\s<>"]+$')][string]$ContactEmail)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$out = Join-Path $root 'target/site'
if (Test-Path -LiteralPath $out) { Remove-Item -LiteralPath $out -Recurse -Force }
New-Item -ItemType Directory -Force -Path (Split-Path $out) | Out-Null
Copy-Item -LiteralPath (Join-Path $root 'site') -Destination $out -Recurse
Get-ChildItem -LiteralPath $out -Recurse -Filter *.html | ForEach-Object {
    $html = (Get-Content -LiteralPath $_.FullName -Raw).Replace('{{CONTACT_EMAIL}}', $ContactEmail)
    if ($html.Contains('{{')) { throw "채우지 않은 자리표시자가 있습니다: $($_.FullName)" }
    Set-Content -LiteralPath $_.FullName -Value $html -NoNewline -Encoding utf8
}
Write-Host "완료: $out"
