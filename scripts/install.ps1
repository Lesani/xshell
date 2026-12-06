# xshell: install (or update) the xshell Desktop on this Windows computer (design-rjw-windows W7,
# xshell#137).
#
#   irm https://github.com/Lesani/xshell/releases/download/<tag>/install.ps1 | iex
#
# It downloads xshell-windows-x86_64-setup.exe (the NSIS installer) of the release this script
# is pinned to and its .sha256, verifies the SHA-256 before anything runs, and runs the
# installer silently for this user: xshell goes to %LOCALAPPDATA%\xshell with a Start menu
# entry and an entry in Settings > Apps (HKCU, no administrator rights). A copy installed
# there from the old zip is replaced in place; settings (%APPDATA%\com.xshell.app) and the
# Ring state (%USERPROFILE%\.xshell) are not touched. If xshell is running from the install
# folder, it says so and closes it first (that ends the sessions running on this computer).
# The installer's result is checked: its exit code and the version it registered
# (HKCU\...\Uninstall\xshell, DisplayVersion). A newer xshell that is installed already (one
# that updated itself) is kept; the same version is not installed again.
#
# It also adds %USERPROFILE%\.xshell\bin to this user's PATH (HKCU\Environment, the value's
# type kept, no second entry): xshell writes the command `xshelld` there when it starts, so
# `xshelld pair` in a terminal shows the words that add this computer to a Ring. An OpenSSH
# session on Windows gets only the system PATH, so the last line also gives the command with
# its full path, quoted for PowerShell.
#
# Nothing is sent but the downloads (User-Agent "xshell-install"). This file is ASCII: the
# typographic characters of the messages are written as [char] codes, so `irm | iex` shows them
# whatever encoding the server announces.
#
# Environment (also for tests): XSHELL_TAG (another release), XSHELL_INSTALL_BASE (download
# base: an http(s) URL, a local folder or a file: URI holding <tag>\<files>), XSHELL_INSTALL_DIR
# (passed to the installer as /D=; default the installer's own, %LOCALAPPDATA%\xshell),
# XSHELL_INSTALL_YES=1 (close a running xshell without asking).

& {
  Set-StrictMode -Version 2
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'

  # Pinned by publish-release.sh: the release this script belongs to.
  $TAG = "v1.6.0-rjw.15"
  $REPO_BASE = "https://github.com/Lesani/xshell/releases/download"
  $SETUP = "xshell-windows-x86_64-setup.exe"
  $UNINSTALL_KEY = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\xshell'

  $tag = if ($env:XSHELL_TAG) { $env:XSHELL_TAG } else { $TAG }
  $base = if ($env:XSHELL_INSTALL_BASE) { $env:XSHELL_INSTALL_BASE.TrimEnd('/', '\') } else { $REPO_BASE }
  $version = $tag -replace '^v', ''
  $apos = [string][char]0x2019
  $dots = [string][char]0x2026

  # Copy install.ps.* (slice 4 copy table), verbatim.
  function Stop-Install([string]$detail) {
    Write-Host ("Couldn" + $apos + "t install xshell. Details: " + $detail) -ForegroundColor Red
    throw 'xshell installation stopped'
  }

  if (-not [Environment]::Is64BitOperatingSystem -or $env:PROCESSOR_ARCHITECTURE -eq 'ARM64') {
    Stop-Install "xshell isn't available for this Windows ($env:PROCESSOR_ARCHITECTURE). Nothing was installed."
  }

  # Semver precedence of two versions: -1, 0 or 1; $null when one is not a version.
  function Compare-Version([string]$a, [string]$b) {
    $re = '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z.-]+)?$'
    $ma = [regex]::Match($a, $re); $mb = [regex]::Match($b, $re)
    if (-not $ma.Success -or -not $mb.Success) { return $null }
    for ($i = 1; $i -le 3; $i++) {
      $x = [decimal]$ma.Groups[$i].Value; $y = [decimal]$mb.Groups[$i].Value
      if ($x -ne $y) { if ($x -lt $y) { return -1 } else { return 1 } }
    }
    $pa = $ma.Groups[4].Success; $pb = $mb.Groups[4].Success
    if (-not $pa -and -not $pb) { return 0 }
    if (-not $pa) { return 1 }
    if (-not $pb) { return -1 }
    $xa = $ma.Groups[4].Value.Split('.'); $xb = $mb.Groups[4].Value.Split('.')
    for ($i = 0; $i -lt [Math]::Min($xa.Count, $xb.Count); $i++) {
      $p = $xa[$i]; $q = $xb[$i]
      if ($p -ceq $q) { continue }
      $pn = $p -match '^[0-9]+$'; $qn = $q -match '^[0-9]+$'
      if ($pn -and $qn) { if ([decimal]$p -lt [decimal]$q) { return -1 } else { return 1 } }
      if ($pn -ne $qn) { if ($pn) { return -1 } else { return 1 } }
      if ([string]::CompareOrdinal($p, $q) -lt 0) { return -1 } else { return 1 }
    }
    if ($xa.Count -eq $xb.Count) { return 0 }
    if ($xa.Count -lt $xb.Count) { return -1 } else { return 1 }
  }

  # The installation the installer registered for this user: @{ Version; Dir } or $null.
  function Get-Installed {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($UNINSTALL_KEY)
    if (-not $key) { return $null }
    try {
      $v = [string]$key.GetValue('DisplayVersion', '')
      $d = ([string]$key.GetValue('InstallLocation', '')).Trim('"')
      return @{ Version = $v; Dir = $d }
    } finally { $key.Close() }
  }

  function Get-Download([string]$name, [string]$to) {
    $from = "$base/$tag/$name"
    if ($from -match '^https?://') {
      [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
      Invoke-WebRequest -UseBasicParsing -UserAgent 'xshell-install' -Uri $from -OutFile $to
    } else {
      $path = if ($from -match '^file:') { ([Uri]$from).LocalPath } else { $from }
      Copy-Item -LiteralPath $path -Destination $to
    }
  }

  $installed = Get-Installed
  $dir = if ($env:XSHELL_INSTALL_DIR) { $env:XSHELL_INSTALL_DIR }
         elseif ($installed -and $installed.Dir) { $installed.Dir }
         else { Join-Path $env:LOCALAPPDATA 'xshell' }
  $done = "xshell $version is installed. Open xshell from the Start menu."
  if ($installed -and (Test-Path -LiteralPath (Join-Path $dir 'xshell.exe'))) {
    $cmp = Compare-Version $installed.Version $version
    if ($cmp -eq 0) { Write-Host $done; return }
    if ($cmp -eq 1) {
      Write-Host "xshell $($installed.Version) is installed, which is newer than $version. It was kept."
      return
    }
  }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ("xshell-install-" + [Guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory -Path $tmp | Out-Null
  try {
    Write-Host ("Downloading the xshell installer" + $dots)
    $exe = Join-Path $tmp $SETUP
    try {
      Get-Download $SETUP $exe
      Get-Download "$SETUP.sha256" (Join-Path $tmp "$SETUP.sha256")
    } catch {
      Stop-Install "the download of xshell $version failed ($($_.Exception.Message)). Nothing was installed."
    }
    $line = (Get-Content -LiteralPath (Join-Path $tmp "$SETUP.sha256") -TotalCount 1)
    $want = if ($line -match '^([0-9A-Fa-f]{64})') { $Matches[1].ToLowerInvariant() } else { '' }
    $got = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not $want -or $want -ne $got) {
      Stop-Install "the downloaded installer does not match its checksum. Nothing was installed. Download again and retry."
    }

    # A running xshell from the install folder holds its files: close it, after saying so.
    $full = [IO.Path]::GetFullPath($dir).TrimEnd('\') + '\'
    $running = @(Get-Process -Name xshell, xshelld -ErrorAction SilentlyContinue | Where-Object {
      $p = $null; try { $p = $_.Path } catch { }
      $p -and $p.StartsWith($full, [StringComparison]::OrdinalIgnoreCase)
    })
    if ($running.Count -gt 0) {
      Write-Host "xshell is running from $dir. Updating it closes xshell, and the sessions running on this computer end."
      $interactive = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected
      if ($env:XSHELL_INSTALL_YES -ne '1' -and $interactive) {
        $answer = Read-Host "Close xshell and continue? [y/N]"
        if ($answer -notmatch '^(y|yes)$') { Stop-Install "xshell is still running. Nothing was installed." }
      } elseif ($env:XSHELL_INSTALL_YES -ne '1') {
        Stop-Install "xshell is running. Close it, then run this command again (or set XSHELL_INSTALL_YES=1). Nothing was installed."
      }
      $running | Where-Object Name -eq 'xshell' | ForEach-Object { $null = $_.CloseMainWindow() }
      $running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
      $running | Where-Object { -not $_.HasExited } | Stop-Process -Force -ErrorAction SilentlyContinue
      $running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
    }

    Write-Host ("Running the xshell installer" + $dots)
    $arguments = @('/S')
    # NSIS takes /D= last and unquoted, spaces included.
    if ($env:XSHELL_INSTALL_DIR) { $arguments += "/D=$($env:XSHELL_INSTALL_DIR)" }
    try {
      $proc = Start-Process -FilePath $exe -ArgumentList $arguments -Wait -PassThru
    } catch {
      Stop-Install "the installer could not be started ($($_.Exception.Message)). Nothing was installed."
    }
    if ($proc.ExitCode -ne 0) { Stop-Install "the installer ended with exit code $($proc.ExitCode)." }
    $after = Get-Installed
    if (-not $after -or $after.Version -ne $version) {
      $found = if ($after) { "'$($after.Version)'" } else { 'nothing' }
      Stop-Install "the installer ended, but it registered $found instead of xshell $version."
    }
    if ($after.Dir) { $dir = $after.Dir }
    if (-not (Test-Path -LiteralPath (Join-Path $dir 'xshell.exe'))) {
      Stop-Install "the installer ended, but $dir has no xshell.exe."
    }
    # A copy from an old zip shipped xshelld.exe beside the Desktop; the installed Desktop
    # embeds its Daemon.
    Remove-Item -LiteralPath (Join-Path $dir 'xshelld.exe') -Force -ErrorAction SilentlyContinue

    # The folder of the `xshelld` command on this user's PATH. Never fatal: xshell works
    # without it.
    try {
      $bin = Join-Path $env:USERPROFILE '.xshell\bin'
      $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
      if (-not $key) { $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }
      try {
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        $current = ''
        if ($key.GetValueNames() -contains 'Path') {
          $kind = $key.GetValueKind('Path')
          $current = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        }
        if ($kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString -and $kind -ne [Microsoft.Win32.RegistryValueKind]::String) {
          throw "the user PATH is not text"
        }
        # The existing value is never rewritten: it is split only to look for the folder
        # (as written or with its variables expanded, any case, with or without a trailing
        # backslash), and the folder is appended to the value as it stands.
        $present = @($current -split ';' | Where-Object {
          $entry = $_.Trim()
          $entry -and (($entry.TrimEnd('\') -ieq $bin) -or
            ([Environment]::ExpandEnvironmentVariables($entry).TrimEnd('\') -ieq $bin))
        })
        if ($present.Count -eq 0) {
          $separator = if ($current -eq '' -or $current.EndsWith(';')) { '' } else { ';' }
          $value = $current + $separator + $bin
          $key.SetValue('Path', $value, $kind)
          # Tells running programs (Explorer, so new terminals) that the environment changed.
          [Environment]::SetEnvironmentVariable('XSHELL_INSTALL_PATH_REFRESH', $null, 'User')
        }
      } finally {
        $key.Close()
      }
    } catch {
      Write-Host "Could not add $bin to your PATH: $($_.Exception.Message)"
    }

    Write-Host $done
    Write-Host 'To pair this computer, keep xshell open and run xshelld pair in a new terminal. Over SSH, use & "$HOME\.xshell\bin\xshelld.cmd" pair.'
  } finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
  }
}
