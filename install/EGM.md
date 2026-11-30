# Installers

`forge-installer.sh` installs the prebuilt `forge` CLI on Apple Silicon and
Intel Macs. It rejects unsupported platforms before contacting GitHub,
selects the requested or latest release, verifies the archive against
`SHA256SUMS`, and installs the binary to `FORGE_INSTALL_DIR` (default
`~/.local/bin`). Set `FORGE_VERSION` to install a specific release.

`sh install/test-installer.sh` checks platform selection without downloading
or installing anything. The macOS sandbox is built into the OS.
