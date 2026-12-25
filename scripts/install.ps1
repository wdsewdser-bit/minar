# Installs Minar for the current user on Windows, or updates it.
#
#   irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1 | iex
#
# With options:
#
#   & ([scriptblock]::Create((irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1))) -Startup
#
# The versions are in %LOCALAPPDATA%\Programs\Minar (or $env:MINAR_INSTALL_DIR). The commands harness and minar are on the
# PATH of the user.

param(
    [string]$Version,    # this version instead of the newest one
    [string]$Archive,    # an archive that is already here
    [switch]$Startup,    # start Minar at sign-in, in a minimized window
    [switch]$Uninstall   # remove Minar; settings and sessions in ~\.harness stay
)

# In a scope of its own: with iex the script runs inside the session of the user.
& {
    $ErrorActionPreference = 'Stop'
    $repository = 'https://github.com/wdsewdser-bit/minar'
    $nodeNeeded = '22.18'
    $root = if ($env:MINAR_INSTALL_DIR) { $env:MINAR_INSTALL_DIR } else { "$env:LOCALAPPDATA\Programs\Minar" }
    $current = "$root\current"
    $shortcut = "$([Environment]::GetFolderPath('Startup'))\Minar.lnk"

    function Test-Node {
        $have = if (Get-Command node -ErrorAction SilentlyContinue) { (node --version) -replace '^v|-.*' } else { '0.0' }
        if ([version]$have -lt [version]$nodeNeeded) { throw "Minar needs Node.js $nodeNeeded or later: https://nodejs.org" }
    }

    function Save-File([string]$url, [string]$file) {
        curl.exe -fsSL --retry 3 -o $file $url
        if ($LASTEXITCODE -ne 0) { throw "Cannot download $url" }
    }

    # Not with Get-FileHash: a Windows PowerShell that was started by a program of PowerShell 7 does not find it.
    function Get-Sha256([string]$file) {
        [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($file))) -replace '-'
    }

    # Downloads an archive, checks it and returns its path.
    function Save-Archive([string]$folder) {
        if ($Version) {
            $number = $Version -replace '^v'
        } else {
            # The page of the newest release forwards to .../releases/tag/v<version>.
            $page = curl.exe -fsSLI -o NUL -w '%{url_effective}' "$repository/releases/latest"
            if ($LASTEXITCODE -ne 0) { throw 'Cannot reach GitHub.' }
            $number = $page -replace '^.*/v'
        }
        $name = "minar-$number-windows-x64.zip"
        $from = "$repository/releases/download/v$number"
        Write-Host "Downloading $name"
        Save-File "$from/$name" "$folder\$name"
        Save-File "$from/SHA256SUMS" "$folder\SHA256SUMS"
        $sum = Get-Sha256 "$folder\$name"
        if ((Get-Content "$folder\SHA256SUMS") -notcontains "$sum  $name") { throw "The checksum of $name is wrong." }
        "$folder\$name"
    }

    # Windows does not let anyone write to a program that runs.
    function Test-Running([string]$directory) {
        if (-not (Test-Path "$directory\harness.exe")) { return $false }
        try { [IO.File]::Open("$directory\harness.exe", 'Open', 'ReadWrite').Dispose(); $false } catch { $true }
    }

    function Remove-Version([string]$directory) {
        # Other versions can use the packages behind this junction too: remove only the junction.
        $packages = Get-Item "$directory\bridge\claude\node_modules" -ErrorAction SilentlyContinue
        if ($packages.LinkType) { $packages.Delete() }
        Remove-Item -Recurse -Force $directory
    }

    # Puts the archive into a directory of its own, which it returns.
    function Expand-Version([string]$file) {
        $new = "$root\versions\.new"
        if (Test-Path $new) { Remove-Item -Recurse -Force $new }
        New-Item -ItemType Directory $new | Out-Null
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [IO.Compression.ZipFile]::ExtractToDirectory($file, $new)
        $unpacked = (Get-ChildItem $new -Directory).FullName
        $line = & "$unpacked\harness.exe" --version
        if ($LASTEXITCODE -ne 0) { throw 'The program does not run on this system.' }
        New-Item -ItemType HardLink -Path "$unpacked\minar.exe" -Target "$unpacked\harness.exe" | Out-Null
        $directory = "$root\versions\$($line.Split(' ')[1])"
        if (Test-Running $directory) { throw "This version is already installed, and it runs. Stop it first." }
        if (Test-Path $directory) { Remove-Version $directory }
        Move-Item $unpacked $directory
        Remove-Item $new
        $directory
    }

    # The packages that the Claude bridge needs. Versions with the same lock file share them: they take 350 MB.
    function Install-Packages([string]$directory) {
        $bridge = "$directory\bridge\claude"
        $packages = "$root\packages\$((Get-Sha256 "$bridge\package-lock.json").Substring(0, 16).ToLower())"
        if (-not (Test-Path $packages)) {
            Write-Host 'Installing the packages for Claude'
            $new = "$packages.new"
            if (Test-Path $new) { Remove-Item -Recurse -Force $new }
            New-Item -ItemType Directory $new | Out-Null
            Copy-Item "$bridge\package.json", "$bridge\package-lock.json" $new
            if (Get-Command npm.cmd -ErrorAction SilentlyContinue) {
                npm.cmd ci --prefix $new --omit=dev --no-audit --no-fund --loglevel=error | Out-Host
            }
            if (-not (Test-Path "$new\node_modules") -or $LASTEXITCODE -ne 0) {
                Remove-Item -Recurse -Force $new
                Write-Warning 'Claude cannot be used yet. Repair npm and run this script again; everything else works.'
                return
            }
            Move-Item $new $packages
        }
        New-Item -ItemType Junction -Path "$bridge\node_modules" -Target "$packages\node_modules" | Out-Null
    }

    # Adds the program to the PATH of the user or removes it. Entries like %USERPROFILE%\bin stay as they are.
    function Set-UserPath([bool]$wanted) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        $before = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $entries = @($before.Split(';') | Where-Object { $_ -and $_ -ne $current })
        if ($wanted) { $entries += $current }
        if (($entries -join ';') -ne $before) {
            $key.SetValue('Path', ($entries -join ';'), 'ExpandString')
            # Tells the programs that run about the change, which writing to the registry does not.
            [Environment]::SetEnvironmentVariable('MINAR_UNUSED', $null, 'User')
        }
        $key.Dispose()
    }

    # Removes other versions and the packages that none needs. A server that still runs needs its files.
    function Remove-Unused([string]$directory) {
        foreach ($old in Get-ChildItem "$root\versions" -Directory) {
            if ($old.FullName -eq $directory) { continue }
            if (Test-Running $old.FullName) {
                Write-Host "Minar $($old.Name) still runs. Stop it and start Minar again to use the new version."
            } else {
                Remove-Version $old.FullName
            }
        }
        $links = Get-Item "$root\versions\*\bridge\claude\node_modules" -ErrorAction SilentlyContinue
        $used = @($links | Where-Object LinkType | ForEach-Object { Split-Path ([string]$_.Target) })
        Get-ChildItem "$root\packages" -Directory | Where-Object { $used -notcontains $_.FullName } | Remove-Item -Recurse -Force
    }

    function Uninstall-Minar {
        $versions = @(Get-ChildItem "$root\versions" -Directory -ErrorAction SilentlyContinue)
        foreach ($version in $versions) {
            if (Test-Running $version.FullName) { throw "Minar $($version.Name) still runs. Stop it first." }
        }
        Set-UserPath $false
        if (Test-Path $shortcut) { Remove-Item $shortcut }
        if (Test-Path $current) { [IO.Directory]::Delete($current) }
        foreach ($version in $versions) { Remove-Version $version.FullName }
        foreach ($directory in "$root\versions", "$root\packages") {
            if (Test-Path $directory) { Remove-Item -Recurse -Force $directory }
        }
        if ((Test-Path $root) -and -not (Get-ChildItem $root)) { Remove-Item $root }
        Write-Host 'Minar is removed. Settings and sessions are still in ~\.harness.'
    }

    if ($Uninstall) {
        Uninstall-Minar
        return
    }
    Test-Node
    New-Item -ItemType Directory -Force "$root\versions", "$root\packages" | Out-Null
    # The paths in junctions and on PATH must be complete.
    $root = Convert-Path $root
    $current = "$root\current"
    $temporary = "$([IO.Path]::GetTempPath())minar-$([guid]::NewGuid())"
    New-Item -ItemType Directory $temporary | Out-Null
    try {
        $file = if ($Archive) { Convert-Path $Archive } else { Save-Archive $temporary }
        $directory = Expand-Version $file
    } finally {
        Remove-Item -Recurse -Force $temporary
    }
    Install-Packages $directory
    if (Test-Path $current) { [IO.Directory]::Delete($current) }
    New-Item -ItemType Junction -Path $current -Target $directory | Out-Null
    Set-UserPath $true
    # For the terminal that this runs in.
    if ($env:Path.Split(';') -notcontains $current) { $env:Path += ";$current" }
    if ($Startup) {
        $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
        $link.TargetPath = "$current\harness.exe"
        $link.Arguments = 'serve --no-open'
        $link.WorkingDirectory = $env:USERPROFILE
        $link.WindowStyle = 7
        $link.Save()
    }
    Write-Host "Minar $(Split-Path -Leaf $directory) is installed. Start it with: harness serve"
    Remove-Unused $directory
}
