# Run from the repository root after scripts/core.sh.
$ErrorActionPreference = 'Stop'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC x64 tools not found' }
& "$vs\Common7\Tools\Launch-VsDevShell.ps1" -Arch amd64 -HostArch amd64 -SkipAutomaticLocation

$dist = (Resolve-Path target/dist).Path
$lib = "$dist\lib"
# Look at imported DLL names. A mention of a runtime in a string is harmless.
foreach ($binary in "$dist\pocketbox.exe", "$lib\pocketbox_c.dll") {
    $imports = & dumpbin.exe /nologo /dependents $binary
    if ($LASTEXITCODE -ne 0 -or !($imports -match '^\s*kernel32\.dll\s*$')) {
        throw "Cannot read imports of $binary"
    }
    $runtime = $imports -match '^\s*(vcruntime|msvcp|msvcr|concrt|vcomp|vccorlib)\d.*\.dll\s*$'
    if ($runtime) { throw "$binary requires $runtime" }
    Write-Host "No Visual C++ redistributable required by $binary"
}

$work = New-Item -ItemType Directory -Path "target/msvc-$([guid]::NewGuid())"
try {
    $env:POCKETBOX_CACHE_DIR = "$work\cache"
    $env:UNKERNEL_RS_CACHE_DIR = $env:POCKETBOX_CACHE_DIR
    $env:POCKETBOX_DATA_DIR = "$work\data"
    $env:Path = "$lib;$env:Path"
    & cl.exe /nologo /utf-8 /std:c11 /MT "/I$lib" crates/pocketbox-c/tests/test.c "$lib\pocketbox_c.dll.lib" "/Fo$work\test.obj" "/Fe$work\test.exe"
    if ($LASTEXITCODE) { throw 'MSVC build failed' }
    # Reproduce the CP949 argument conversion failure with two Hangul syllables.
    $boxes = New-Item -ItemType Directory -Path "$work\boxes `u{D55C}`u{AE00}"
    & "$work\test.exe" $boxes.FullName
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath "$boxes\copy.qcow2")) {
        throw 'MSVC C API test failed'
    }
} finally {
    $root = (Resolve-Path target).Path
    if ($work.Parent.FullName -eq $root -and $work.Name -match '^msvc-[0-9a-f-]{36}$') {
        Remove-Item -LiteralPath $work.FullName -Recurse -Force
    }
}
