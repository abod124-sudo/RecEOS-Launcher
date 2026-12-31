# Rec EOS Launcher

_Formerly Radium Launcher._

An **unofficial** launcher for Rec Room revival servers.

| Server | Site |
| :--- | :--- |
| **Rec EOS**  | [rec-eos.com](https://rec-eos.com/) |
| **Radium** (down for maintenance) | [radie.app](https://www.radie.app/) |
| **Vanilla** | [vanillarec.net](https://vanillarec.net/) |
| **Stella** | [Discord](https://discord.com/invite/stella-rr) |

## Showcase

### Steam 2003 Green Theme
| Home Tab | Rooms Tab | People Tab |
| :---: | :---: | :---: |
| ![Home Tab (Steam Green)](docs/screenshots/steam-green-home.png) | ![Rooms Tab (Steam Green)](docs/screenshots/steam-green-rooms.png) | ![People Tab (Steam Green)](docs/screenshots/steam-green-people.png) |

### Black & White Theme
| Home Tab | Rooms Tab | People Tab |
| :---: | :---: | :---: |
| ![Home Tab (Black & White)](docs/screenshots/black-white-home.png) | ![Rooms Tab (Black & White)](docs/screenshots/black-white-rooms.png) | ![People Tab (Black & White)](docs/screenshots/black-white-people.png) |

### New in 4.0 (Black & White Theme)
| Chats | Notifications |
| :---: | :---: |
| ![Chats tab](docs/screenshots/chats.png) | ![Notifications](docs/screenshots/notifications.png) |

| Four revivals in one launcher | Tray menu |
| :---: | :---: |
| ![Revival switcher](docs/screenshots/network-switcher.png) | <img src="docs/screenshots/tray-menu.png" alt="Tray menu" width="230"> |

---

## Features

- **Switch servers** — Swap between Rec EOS, Radium, Vanilla and Stella from the
  sidebar or the tray menu. Each keeps its own client install, so all of them can be
  installed at once. Radium is greyed out while it's down for maintenance.
- **Rec EOS** — Downloads the stock client, then patches in the Rec EOS mod from its
  signed update server (every file is checked against the release signature before
  it's installed). Sign in to see your friends and who's online, JOIN a friend or PLAY
  a room straight from the launcher, cheer and favorite rooms, get notifications and
  game invites, chat with friends in the **Chats** tab, and follow this week's
  challenges in **Weekly**. If the mod doesn't start with the game, the launcher tells
  you the likely reason.
- **Vanilla** — Downloads and updates the game files and changes Vanilla's game options.
  Vanilla's anti-cheat needs its own launcher, so PLAY goes through that; the launcher
  can install it for you.
- **Stella** — Downloads and launches the game and keeps Stella's patch up to date.
  Stella's sign-in now requires its own anti-cheat, so the launcher can't sign in for
  you: rooms, people, friends, invites and notifications are off for Stella. The game
  signs in by itself.
- **Notifications** — Invites, friend requests and new chat messages show in the bell
  and as desktop pop-ups (held back while the game is running, so a full-screen game
  isn't interrupted).
- **Tray menu** — Right-click the tray icon for a skinned panel: PLAY, download
  progress, Screen / VR, your friends with JOIN, your Rec EOS chats, the pages, and
  the revival switcher.
- **Browse** — Rooms with search, tag filters and sorting; player profiles with photos
  and rooms; and a photo feed on Vanilla.
- **Client management** — Downloads and extracts the game client in-app with live speed
  and ETA, checks for enough disk space first (on Windows), resumes interrupted
  downloads, checks the Rec EOS client against a pinned hash, repairs a damaged install,
  detects outdated installs, and launches the game.
- **15 skins** — Steam 2003 Green, Windows 95 / 98 / XP / Vista / 7, Mac OS Classic and
  Aqua, Modern Dark and more — plus a **Liquid Glass** effect with your own tint or
  background picture.
- **Diagnostics** — A searchable, filterable log that is kept on disk for each session,
  a Report a Problem dialog that shows exactly what it sends (and can attach the session
  that crashed), server status on startup, and third-party antivirus detection.
- **Stays current** — Checks GitHub for signed launcher updates on startup and while it
  sits in the tray, and saves every setting the moment you change it.

---

## Download

Get the latest version from the [Releases page](https://github.com/abod124-sudo/RecEOS-Launcher/releases/latest):

- **Windows (x64)** — the installer, ending in `x64-setup.exe`.
- **Linux (x64; Ubuntu 22.04+, Debian 12+)** — the `.AppImage`. Linux support is new. It
  runs the games through Proton and updates itself like the Windows version. See
  [Linux](docs/linux.md) for setup and what is confirmed so far.

Already on Radium Launcher? The installer moves it over and keeps your settings and game
files: the app goes from `%LOCALAPPDATA%\Radium Launcher` to `%LOCALAPPDATA%\Rec EOS Launcher`
and your shortcuts, taskbar pin and "Start with Windows" setting follow it. Settings and logs move
from `com.radium.launcher` to `com.receos.launcher` the first time the new version starts.

---

## File Locations

On Windows ([Linux locations](docs/linux.md#files)):

```
%APPDATA%\com.receos.launcher\
  ├── config.json         - saved settings
  ├── client-receos\      - Rec EOS game files
  ├── client\             - Radium game files
  └── client-stella\      - Stella game files

%APPDATA%\VanillaLauncher\Installs\Vanilla\   - Vanilla game files
```

The Rec EOS, Radium and Stella folders can be moved in Settings → Game folders. Vanilla's is
the one its own launcher uses. Uninstalling one server never touches the others.

---

## Building from source

Requires the [Rust toolchain](https://rustup.rs/) and Node.js.

```bash
npm install
npm run dev     # run the launcher
npm run build   # produce the installer
npm run test:ui
cd src-tauri && cargo test
```

On an ARM64 PC (a Surface Pro, say), use `npm run dev:x64` and `npm run build:x64`
instead. The Steamworks SDK ships its Windows library for x64 only, so an ARM64
build fails to link; the x64 build runs under Windows' emulation. The target
needs adding once: `rustup target add x86_64-pc-windows-msvc`.

---

## Note

Parts of this launcher's codebase were written/co-authored with the help of AI coding assistants.

---

## License

Copyright (C) 2026 abod124-sudo.

Rec EOS Launcher is free software under the [GNU General Public License v3](LICENSE), with
extra terms in [NOTICE](NOTICE). You may use, change and share it, and a version you share
must also be GPL-3.0 with its source published. A version you share must also:

- keep the credit "Based on Rec EOS Launcher by abod124-sudo" with a link to this repository,
  shown on its About screen;
- say that it's modified, and not present itself as the original;
- use its own name and logo, not "Rec EOS" or the Rec EOS logo and icons.
