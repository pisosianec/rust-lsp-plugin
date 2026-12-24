# Optional registration for an installed Windows x64 release. Never run by the MCP server.
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)]
    [string] $Executable,
    [Parameter(Mandatory)]
    [string] $Config,
    [switch] $Unregister
)

$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess -or $env:OS -ne 'Windows_NT') {
    throw 'Use 64-bit PowerShell on Windows.'
}

function Get-DesktopHostPath([string] $Path) {
    if ($Path -notmatch '^[a-zA-Z]:[\\/]' -or $Path -match '["\r\n]') {
        throw 'Expected an absolute local file path.'
    }
    $full = [IO.Path]::GetFullPath($Path)
    if (-not $Unregister -and -not (Test-Path -LiteralPath $full -PathType Leaf)) {
        throw 'The installed executable and Codex configuration must already exist.'
    }
    return $full
}

$exe = Get-DesktopHostPath $Executable
$settings = Get-DesktopHostPath $Config
if ([IO.Path]::GetFileName($exe) -ine 'rust-lsp-plugin.exe') {
    throw 'Expected the installed rust-lsp-plugin.exe.'
}

$class = 'HKCU:\Software\Classes\CLSID\{0188db67-f4a1-40b1-a505-889da6ac5c4e}'
$server = "$class\LocalServer32"
$command = '"{0}" --pipe-host --codex-config "{1}"' -f $exe, $settings
if (Test-Path -LiteralPath $class) {
    $parent = Get-Item -LiteralPath $class
    if ($parent.ValueCount -ne 0 -or $parent.SubKeyCount -ne 1 -or
        -not (Test-Path -LiteralPath $server)) {
        throw 'Unexpected registration. No changes made.'
    }
    $current = Get-Item -LiteralPath $server
    if ($current.SubKeyCount -ne 0 -or $current.ValueCount -ne 2 -or
        $current.GetValue('') -cne $command -or $current.GetValue('ServerExecutable') -cne $exe -or
        $current.GetValueKind('') -ne 'String' -or $current.GetValueKind('ServerExecutable') -ne 'String') {
        throw 'Registration differs. Unregister the previous installation with its original paths first.'
    }
    if ($Unregister -and $PSCmdlet.ShouldProcess($server, 'Unregister Rust MCP desktop host')) {
        Remove-Item -LiteralPath $server
        Remove-Item -LiteralPath $class
    }
    return
}

if ($Unregister -or -not $PSCmdlet.ShouldProcess($server, 'Register Rust MCP desktop host')) {
    return
}

# Refuse to overwrite an existing or concurrently installed class.
$null = New-Item -Path $class
$createdServer = $false
try {
    $null = New-Item -Path $server -ItemType String -Value $command
    $createdServer = $true
    $null = New-ItemProperty -LiteralPath $server -Name ServerExecutable -PropertyType String -Value $exe
} catch {
    if ($createdServer) {
        $partial = Get-Item -LiteralPath $server
        if ($partial.SubKeyCount -eq 0 -and $partial.ValueCount -eq 1 -and
            $partial.GetValue('') -ceq $command) {
            Remove-Item -LiteralPath $server
        }
    }
    $partialClass = Get-Item -LiteralPath $class
    if ($partialClass.SubKeyCount -eq 0 -and $partialClass.ValueCount -eq 0) {
        Remove-Item -LiteralPath $class
    }
    throw
}
