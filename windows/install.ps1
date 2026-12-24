# Installs or updates this copy of Spotifast in D:\spotifast\app from the
# repository's "latest" GitHub release, and keeps it updated by itself.
#
#   powershell -ExecutionPolicy Bypass -File install.ps1          install, update now
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Update  update only (used by the daily task)
param(
    [switch]$Update,
    [string]$Repo = "__REPO__",
    [string]$Folder = "D:\spotifast\app"
)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"   # much faster downloads
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$exe = Join-Path $Folder "spotifast.exe"
$stamp = Join-Path $Folder "build.txt"
$base = "https://github.com/$Repo/releases/download/latest"

$drive = Split-Path -Qualifier $Folder
if (-not (Test-Path "$drive\")) {
    Write-Host "There is no $drive drive on this PC. Run it again with -Folder, for example:"
    Write-Host "  install.ps1 -Folder `"$env:LOCALAPPDATA\Spotifast`""
    exit 1
}
New-Item -ItemType Directory -Force -Path $Folder | Out-Null

# Which build is published, and which one is installed.
$check = Join-Path $env:TEMP "spotifast-build.txt"
try {
    Invoke-WebRequest -UseBasicParsing "$base/build.txt" -OutFile $check
    $latest = (Get-Content $check -Raw).Trim()
} catch {
    Write-Host "Couldn't reach GitHub ($Repo). Nothing changed."
    exit 0
}
$installed = if (Test-Path $stamp) { (Get-Content $stamp -Raw).Trim() } else { "" }

if ($latest -ne $installed -or -not (Test-Path $exe)) {
    if (Get-Process -Name spotifast -ErrorAction SilentlyContinue) {
        if ($Update) {
            # Never close Spotifast under you: try again next time.
            exit 0
        }
        Write-Host "Closing Spotifast to update it (it opens again from the shortcut)..."
        Get-Process -Name spotifast | Stop-Process -Force
        Start-Sleep -Seconds 2
    }
    Write-Host "Downloading Spotifast build $($latest.Substring(0, 7))..."
    $tmp = "$exe.download"
    try {
        Invoke-WebRequest -UseBasicParsing "$base/spotifast.exe" -OutFile $tmp
    } catch {
        Remove-Item -Force -ErrorAction SilentlyContinue $tmp
        Write-Host "The download didn't finish. Nothing changed; try again later."
        exit 0
    }
    Move-Item -Force $tmp $exe
    Set-Content -Path $stamp -Value $latest -NoNewline
    Write-Host "Installed in $Folder."
} elseif (-not $Update) {
    Write-Host "Spotifast is already up to date."
}

if (-not $Update) {
    # Start menu and desktop shortcuts.
    $shell = New-Object -ComObject WScript.Shell
    foreach ($dir in @([Environment]::GetFolderPath("Programs"), [Environment]::GetFolderPath("Desktop"))) {
        $link = $shell.CreateShortcut((Join-Path $dir "Spotifast.lnk"))
        $link.TargetPath = $exe
        $link.WorkingDirectory = $Folder
        $link.Save()
    }

    # Keep it updated: check at sign-in and every day, quietly. A copy of
    # this script lives next to Spotifast so the task can run it.
    $self = Join-Path $Folder "install.ps1"
    if ($PSCommandPath -and $PSCommandPath -ne $self) {
        Copy-Item -Force $PSCommandPath $self
    } elseif (-not $PSCommandPath) {
        Invoke-WebRequest -UseBasicParsing "$base/install.ps1" -OutFile $self
    }
    $action = New-ScheduledTaskAction -Execute "powershell.exe" `
        -Argument "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$self`" -Update -Repo $Repo -Folder `"$Folder`""
    $triggers = @(
        (New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME),
        (New-ScheduledTaskTrigger -Daily -At 4am)
    )
    $settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -DontStopIfGoingOnBatteries -AllowStartIfOnBatteries
    try {
        Register-ScheduledTask -TaskName "Spotifast update" -Action $action -Trigger $triggers `
            -Settings $settings -Force | Out-Null
    } catch {
        # Some PCs allow a sign-in trigger only with admin rights.
        Register-ScheduledTask -TaskName "Spotifast update" -Action $action -Trigger $triggers[1] `
            -Settings $settings -Force | Out-Null
    }
    Write-Host "Spotifast updates itself every day from now on."
    Write-Host "Open it from the Start menu or the desktop shortcut."
    Write-Host "Already signed in before? Your settings and sign-in carry over."
}
