# Updates are signed, act on the machine, and follow a release channel

Until now an update was checked by checksum only, a Desktop built from this repository could not update itself, and an update over the Ring replaced only the Daemon, leaving a Desktop installed on that machine on its old version. Three decisions change that.

**Every build is signed.** One key pair signs every published file. The public key is built into the Desktop and the Daemon, and a build is installed only when its signature verifies; the checksum stays as a second check. With checksums alone, whoever controlled the release server could ship a build. No machine accepts an unsigned build, development builds included.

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
