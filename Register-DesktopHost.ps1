# Keep the plugin's registration command compatible with existing installations.
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)]
    [string] $Executable,
    [Parameter(Mandatory)]
    [string] $Config,
    [switch] $Unregister
)

$ErrorActionPreference = 'Stop'
if ([IO.Path]::GetFileName($Executable) -ine 'rust-lsp-plugin.exe') {
    throw 'Expected the installed rust-lsp-plugin.exe.'
}
& (Join-Path $PSScriptRoot 'codex-desktop-host/Register-DesktopHost.ps1') @PSBoundParameters
