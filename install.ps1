# Sets up a PC for Crew: installs what it needs, connects it to your other devices and
# opens Crew, where you choose your password. Safe to run again, also to update.
#
# In PowerShell:  irm https://raw.githubusercontent.com/kerwinmok/AGENT-SETUP/main/install.ps1 | iex

& {
    $ErrorActionPreference = 'Stop'
    $download = 'https://github.com/kerwinmok/AGENT-SETUP/releases/latest/download/crew.exe'
    $crew = Join-Path $HOME '.crew\bin\crew.exe'
    $settings = Join-Path $HOME '.crew\config.json'
    $tailscale = Join-Path $env:ProgramFiles 'Tailscale\tailscale.exe'

    function Install-Missing($name, $id, $isThere) {
        if (& $isThere) { return Write-Host "$name is already installed." }
        if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
            throw "Windows' installer (winget) is missing. Get 'App Installer' from the Microsoft Store, then run this again."
        }
        Write-Host "Installing $name. Say yes if Windows asks."
        winget install --id $id --exact --source winget --silent --accept-package-agreements --accept-source-agreements | Out-Host
        # programs that were just installed are only on the Path of new windows
        $env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not (& $isThere)) { throw "$name couldn't be installed. Run this again and say yes when Windows asks." }
    }

    function Get-TailscaleState {
        # right after installing, Tailscale needs a moment before it answers
        foreach ($try in 1..20) {
            try { $status = & $tailscale status --json 2>$null | Out-String | ConvertFrom-Json } catch { $status = $null }
            if ($status.BackendState -and $status.BackendState -ne 'NoState') { return $status.BackendState }
            Start-Sleep 1
        }
        throw "Tailscale doesn't answer. Restart the PC and run this again."
    }

    # a name for this PC, which also becomes its address: "Home PC" is found at http://home-pc
    $name = ''
    if (Test-Path $settings) { $name = (Get-Content $settings -Raw | ConvertFrom-Json).pc }
    if (-not $name) {
        $name = Read-Host "What should this PC be called, like home-pc? [$($env:COMPUTERNAME.ToLower())]"
        if (-not $name.Trim()) { $name = $env:COMPUTERNAME }
    }
    $address = ($name.Trim().ToLower() -replace '[^a-z0-9]+', '-').Trim('-')
    if (-not $address) { throw 'Use a name with letters or digits.' }

    Install-Missing 'Git' 'Git.Git' { [bool](Get-Command git -ErrorAction SilentlyContinue) }
    Install-Missing 'Rojo' 'Rojo.Rojo' { [bool](Get-Command rojo -ErrorAction SilentlyContinue) }
    Install-Missing 'Claude Code' 'Anthropic.ClaudeCode' {
        (Test-Path (Join-Path $HOME '.local\bin\claude.exe')) -or [bool](Get-Command claude -ErrorAction SilentlyContinue)
    }
    Install-Missing 'Tailscale' 'Tailscale.Tailscale' { Test-Path $tailscale }

    Write-Host 'Getting Crew.'
    $fresh = Join-Path $env:TEMP 'crew-setup.exe'
    curl.exe -fsSL -o $fresh $download
    if ($LASTEXITCODE) { throw "Couldn't download Crew. Check your internet and run this again." }
    & $fresh setup --name $name.Trim()
    if ($LASTEXITCODE) { throw "Crew couldn't install itself." }
    Remove-Item $fresh
    if ($env:Path -notlike '*\.crew\bin*') { $env:Path += ";$(Split-Path $crew)" } # so that crew works in this window too

    if ((Get-TailscaleState) -ne 'Running') {
        Write-Host ''
        Write-Host 'Your browser opens now. Sign in to Tailscale with the SAME account on every PC and on your phone.'
        $ErrorActionPreference = 'Continue' # Tailscale prints the address as if it were an error
        & $tailscale up 2>&1 | ForEach-Object {
            if ("$_" -match 'https://\S+') { Write-Host $Matches[0]; Start-Process $Matches[0] }
        }
        $ErrorActionPreference = 'Stop'
        if ((Get-TailscaleState) -ne 'Running') { throw 'Tailscale is not signed in yet. Run this again.' }
    }
    & $tailscale set --hostname=$address

    & $crew app --remote
    Write-Host ''
    Write-Host 'Almost done. In the Crew window that just opened:'
    Write-Host '  1. Tick "Let my devices see and use this PC".'
    Write-Host '  2. Choose a password. Use the same one on all your PCs.'
    Write-Host "Then open http://$address on any of your devices and type that password."
    Write-Host ''
    Write-Host 'To let agents work by themselves on this PC: connect it to a game (crew join <address of the repo>),'
    Write-Host 'then press Autopilot in the Crew window. The first time, it asks you to sign in to Claude.'
}
