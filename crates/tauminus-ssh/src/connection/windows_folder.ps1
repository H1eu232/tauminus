# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

$shell = $selected
if (!$shell -or ![IO.File]::Exists($shell)) {
    $shell = (Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -ErrorAction SilentlyContinue).DefaultShell
    if (!$shell) { $shell = $env:ComSpec }
    $shellArgs = @()
}
# cmd silently substitutes the Windows directory when started in a UNC path.
# Only offer a UNC shell when the chosen program supports a UNC working directory.
if ($dir[0] -eq [char]92 -and [IO.Path]::GetFileName($shell) -notin @('powershell.exe', 'pwsh.exe')) {
    [Console]::Write('~tauminus:cwd:3~')
    exit 1
}
try {
    Set-Location -LiteralPath $dir -ErrorAction Stop
    [Environment]::CurrentDirectory = (Get-Location).ProviderPath
} catch {
    $code = if ([IO.File]::Exists($dir)) { 2 } elseif ([IO.Directory]::Exists($dir)) { 3 } else { 1 }
    [Console]::Write("~tauminus:cwd:$code~")
    exit 1
}
[Console]::Write('~tauminus:cwd:0~')
& $shell @shellArgs
exit $LASTEXITCODE
