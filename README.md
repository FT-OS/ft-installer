# ft-installer

Rust CLI installer engine: GPT partitioning, btrfs/ext4, UEFI/BIOS GRUB, directory or tarball payload.

## Role (with the GTK installer)

Two installers, by environment: **this Rust installer is the
CLI-environment installer** (terminal/live-ISO text installs — the
path proven end-to-end in UEFI+BIOS VMs). `ft-linux-installer` is the
GUI-environment installer for the graphical live session (GUI
milestone). CLI installs use this engine.

Part of the FT Linux organization. Former monorepo path: `services/ft-installer/`.
Full documentation: `../ft-linux-docs/` (non-repository docs folder).

Initial snapshot copied 2026-12-20 during the organization move; see
`../ft-linux-docs/MIGRATION-MAP.md`.
