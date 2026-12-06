# Updates are signed, act on the machine, and follow a release channel

Until now an update was checked by checksum only, a Desktop built from this repository could not update itself, and an update over the Ring replaced only the Daemon, leaving a Desktop installed on that machine on its old version. Three decisions change that.

**Every build is signed.** One key pair signs every published file. The public key is built into the Desktop and the Daemon, and a build is installed only when its signature verifies; the checksum stays as a second check. With checksums alone, whoever controlled the release server could ship a build. No machine accepts an unsigned build, development builds included. One exception: the install scripts (`install.sh`, `install.ps1`) check only the checksum, because a first installation trusts the server that delivered the script, and a signature check inside that same script would add nothing.

**An update acts on the machine.** The request goes to the machine's Daemon, as before (ADR-0019), and now updates the Desktop installed beside it as well, whether that Desktop is open or closed. On Linux and macOS the Daemon replaces the Desktop's file, updates itself and tells an open Desktop to restart. On Windows, where the Daemon lives only while its Desktop is open, the Daemon hands the request to that Desktop. The window on the other machine restarts without asking anyone there; the confirmation on the requesting side says so. A Desktop updates itself through the Tauri updater, which upstream already uses, pointed at our release server and key until this project merges with upstream; the Desktop therefore ships in that updater's formats (an AppImage on Linux, an installer on Windows). A machine that cannot reach the release server receives the signed builds through the Desktop that asked.

**Machines follow a Release Channel.** Stable holds releases; dev holds every published development build and each release. A development build has its own version between two releases, so versions alone decide what is newer and builds of one version are never compared: "build differs" and "Use this Desktop's build" (ADR-0003's note) are gone. The channel is a setting of each Desktop. An update it asks of a machine carries the channel, and a Desktop updated this way adopts it, so one choice reaches every machine that Desktop updates. Nothing is ever downgraded.

This supersedes, in ADR-0019, the amendment that sends the asking Desktop's own Daemon build to a Host without a route to the release server.

## Considered Options

- **Checksums only, with our own replacement of a bare binary.** Chosen first and withdrawn: it would have been a second update mechanism beside upstream's, and it left the release server fully trusted.
- **Sign our own bare binaries and keep the current install layout.** The same protection without changing how the Desktop is installed, but still not upstream's update path, so the merge would force the change anyway.
- **The open Desktop leads its own update, the Daemon acts only when it is closed.** Rejected on Linux: two paths to one result. Kept on Windows, where no other path exists.
- **A channel per Ring, or stored on every Host.** Rejected: a synced Ring setting that takes the choice from other members, or a setting to maintain on every machine. Hosts never update on their own, so the asking Desktop's channel is enough.

## Consequences

- Losing the private key ends updates for every installed machine; they must be reinstalled by hand. The key is kept in two places.
- At the merge with upstream, the last release under this key switches the built-in public key and the endpoint.
- Only the newest development build is kept; returning to an earlier one means rebuilding it.

## Note: the Linux Desktop is an AppImage (slice 3, Lesani/xshell#135)

- The Linux Desktop ships as one AppImage, `~/.xshell/bin/xshell.AppImage`, started by a small launcher with `APPIMAGE_EXTRACT_AND_RUN=1`. Extract-and-run needs no FUSE (libfuse2 is missing by default on current Ubuntu and Fedora), and every window process runs from its own extracted copy, so replacing the file under a running window is safe. Old extracts are deleted at start once no process uses them.
- It is built on Ubuntu 22.04, so its glibc floor is 2.35: Ubuntu 22.04 and later, Debian 12 and later, Fedora, Arch and openSUSE Tumbleweed/Leap 16. RHEL 9 and other systems with an older glibc are not supported. The release notes say so.
- The Desktop checks its channel's `latest.json` and downloads through the Tauri updater with `requireSignedVersion`, so a signature binds the build to the version it was published as. It installs with a replacement of its own rather than the updater's: the new file is written beside the old one, the old one is kept as `xshell.AppImage.prev`, and a rename puts the new one in place, so a crash never leaves a partial file. One update runs at a time on a machine (`~/.xshell/desktop.lock`), and it must be strictly newer than the AppImage installed now (`xshell.AppImage.version`).

## Note: the Windows Desktop runs its installer (slice 5, Lesani/xshell#137)

- The Windows Desktop ships as an NSIS installer that installs for the current user (`%LOCALAPPDATA%\xshell`) and refuses downgrades. Only the registered installation updates itself: the running `xshell.exe` must lie in the folder the installer recorded (`InstallLocation` under `HKCU\…\Uninstall\xshell`); a zip install or a copied executable shows how to install instead (`not-installed`).
- The Tauri updater verifies the installer (signature and signed version), runs it and exits the process; the installer restarts xshell. Before that the Desktop ends its Host links and its Daemon in order (so its records are written) and writes a pending record, `%USERPROFILE%\.xshell\server\machine-update`. The next start reads it: on the target version it adopts the recorded channel, on any other version it reports once that the last update did not install. The channel is adopted only after a successful install. An update must be strictly newer than the version the installer registered (`DisplayVersion`), and one runs at a time per machine (`~/.xshell/desktop.lock`).
- A machine update asked by another Desktop goes to the Daemon, which hands it to the Desktop that started it (`--owner-updates`; that Desktop's connection is recognized by its process id). One operation, bound to the asking connection: the owning Desktop downloads and verifies the installer (or verifies the one the asking Desktop sent when the machine cannot reach the release server), holds it, and installs it only on that connection's commit. The asking Desktop then waits for the machine to come back on the version alone; an installer carries no readable build stamp.
- Terminals on that machine end and come back as new shells; agent sessions resume. Every Windows Daemon without this capability (rjw.14 and older) shows the manual PowerShell install command once; the earlier Daemon-only swap is gone. Desktops no longer embed a Daemon for another operating system: saved SSH routes download the signed release build.
