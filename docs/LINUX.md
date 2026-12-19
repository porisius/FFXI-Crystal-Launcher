# FINAL FANTASY XI on Linux: crystal-install

`crystal-install` puts FINAL FANTASY XI on a Linux PC for a LandSandBoat server, ready for
[XI on Anything](https://github.com/rubymatrix/xi-on-anything), which runs the game natively (no
Wine). It needs no Windows, no Wine and no Square Enix setup program. Every file is checked
against Square Enix's own lists before it is used.

Crystal Launcher itself doesn't run on Linux yet. This is the installer and updater part of it.

## What you need

- A 64-bit Linux PC that runs XI on Anything (glibc 2.35 or later, as Ubuntu 22.04 has; current
  rolling distributions such as CachyOS are fine).
- About 15 GB of free space.
- The LandSandBoat server's host name (for example `ffxi.example.com`).

## Install

1. Download `crystal-install-<version>-linux-x86_64.tar.gz` from the
   [releases page](https://github.com/porisius/FFXI-Crystal-Launcher/releases) and unpack it:
   ```sh
   tar -xzf crystal-install-*-linux-x86_64.tar.gz
   ```
2. Install the game for your server:
   ```sh
   ./crystal-install --game "$HOME/Games/FINAL FANTASY XI" --server ffxi.example.com
   ```
   The folder should be named `FINAL FANTASY XI`: XI on Anything looks for that name.
3. Start XI on Anything and choose that folder if it doesn't find it by itself.

### When the server has no full mirror

A server that offers a client file mirror with every file (its admin uploaded "Every file" from
Crystal Launcher) provides the whole game. Without one, `crystal-install` needs Square Enix's
official installer download: get the five files `FFXIFullSetup_US.part1.exe` to
`FFXIFullSetup_US.part5.rar` from the
[PlayOnline download page](https://www.playonline.com/ff11us/download/media/install_win.html)
into one folder, then:

```sh
./crystal-install --game "$HOME/Games/FINAL FANTASY XI" --installer ~/Downloads --server ffxi.example.com
```

Unpacking the download uses libarchive, which most Linux desktops already have (the package is
called `libarchive` or `libarchive13`).

## Keeping it up to date

Run the same command again whenever the server moves to a new client version. It checks the
installed files and downloads only what changed. An interrupted run picks up where it stopped.

## Options

| Option | Meaning |
|---|---|
| `--game <folder>` | The FINAL FANTASY XI folder to install or update. |
| `--server <host>` | The server: its launcher manifest gives the client version and its mirror. |
| `--installer <folder>` | Square Enix's installer download, or an unpacked `FFXIFullSetup_US`. |
| `--version <stamp>` | Install this client version instead of the server's (for example `30261102_0`). |
| `--mirror <url>` | Use this client file mirror instead of the server's. |
| `--no-mirror` | Download everything from Square Enix's patch servers. |
