# Moving the launcher's input from SDL2 to SDL3: notes for a decision

Status: research only (2026-12-05). Nothing here is implemented. The change
belongs in rea-launcher-sdk (`rea-launcher-native`'s `sdl` and `feeder`
features), so it affects every launcher built on it, not only this hub.
These notes are for the SDK's maintainer to decide whether the move is
worth it, and when.

## What started this

A Nintendo Switch 2 Pro Controller (USB `057e:2069`) on Windows 11, with
the launcher started from Steam as a non-Steam shortcut and Steam Input on.
The controller has no Windows driver: without Steam (or a translator such
as Connect Your Pro) it sends nothing at all.

- The launcher's controller test shows every input right: sticks,
  triggers, shoulders, face buttons.
- In Initial D 8, most menu inputs do nothing, the left trigger steers,
  d-pad down confirms. Mashing every button opens the Factory now and
  then.
- With Steam closed and Connect Your Pro presenting the pad as an Xbox 360
  controller, the game plays normally.

### Why it fails under Steam

Steam Input only translates the controller for the program Steam thinks
is in front. With the game running (launched from Steam, game on the
calibration screen), the processes and Steam's overlay module were:

| Process | Bits | Parent | `gameoverlayrenderer` loaded |
|---|---|---|---|
| `initiald-launcher.exe` | 64 | `steam.exe` | yes |
| `arcade-launcher.exe` | 64 | `initiald-launcher.exe` | yes |
| `wal-loader.exe` | 32 | `arcade-launcher.exe` | no |
| `InitialD8_GLW_RE_SBZZ_redumped_.exe` | 32 | `wal-loader.exe` | no (has `dinput8.dll`, `wal_ringedge.dll`) |
| `picodaemon.exe` | 32 | second `wal-loader.exe` | no |

The 32-bit modules were read from a 32-bit PowerShell, so the "no" answers
are real. Steam's overlay also opened over the launcher, never over the
game. Steam follows the launcher into `arcade-launcher.exe` but loses it at
the 64-to-32-bit step into `wal-loader.exe`, so the game window is not part
of the Steam app. Once it has focus, Steam stops feeding its virtual pad to
the launcher (the feed to the game goes idle) and switches the controller
to its Desktop Layout, keyboard and mouse sent to the game window.

The game picks those up itself. `InitialD8_GLW_RE_SBZZ_redumped_.exe`
imports `dinput8.dll!DirectInput8Create`, and the ID8 profile does not set
windowsarcadeloader's `WAL_DINPUT_DISABLE`, so the game's own DirectInput
reads whatever Windows shows it. A test with `WAL_DINPUT_DISABLE=1` (a
user profile override, since removed) made every input dead: what moved the
menus before came only from the game's DirectInput, none from the
launcher.

### Two ways out

1. Load Steam's 32-bit overlay into the game so Steam keeps translating
   while it is in front. Set aside: the overlay hooks `wglSwapBuffers`,
   which the ID8 payload already hot-patches, and the owner of this fork
   does not want anything that could add to the game's load time.
2. Read the controller in the launcher without Steam, through SDL3's
   Switch 2 driver, with Steam Input off for the shortcut. That is what the
   rest of these notes look at.

## What SDL3 would bring

- Switch 2 controllers. SDL3 3.4 has a HIDAPI driver for them
  (`src/joystick/hidapi/SDL_hidapi_switch2.c`): the Pro Controller, Joy-Con
  2 and the GameCube controller sold for Switch 2. SDL2 has none, and
  SDL2 2.32.x only gets fixes now; new device support lands in SDL3.
- One SDL for the whole stack. lindbergh-loader is already built here with
  SDL 3.2.26 for ID4/ID5 (`RUNTIME_NOTES.md`, the Lindbergh section).
- Maintained Rust bindings: `sdl3-sys` 0.7.4 (SDL 3.4.22) and `sdl3`
  0.23.0 on crates.io. The SDK calls SDL through `sdl2::sys` almost
  everywhere, so `sdl3-sys` alone would do.

## What it costs

### SDK code

All SDL calls live in two files of SDK v0.12.10:
`crates/rea-launcher-native/src/sdl/mod.rs` (553 lines) and
`sdl/haptic.rs` (254 lines), about 70 SDL2 functions and constants, used by
`feeder.rs`. SDL3 renamed or reshaped most of them:

- game controllers became gamepads (`SDL_GameControllerOpen` to
  `SDL_OpenGamepad`, `SDL_GameControllerRumble` to `SDL_RumbleGamepad`);
- joysticks are listed by instance id (`SDL_GetJoysticks`) instead of a
  device index from `SDL_NumJoysticks`;
- functions return `bool` instead of `0`/`-1`, and `SDL_Init`'s flags
  changed (`SDL_INIT_GAMEPAD`);
- the haptic API was renamed (`SDL_OpenHapticFromJoystick`,
  `SDL_CreateHapticEffect`, `SDL_RunHapticEffect`, `SDL_SetHapticGain`,
  `SDL_SetHapticAutocenter`);
- events are `SDL_EVENT_*`, GUID strings come from `SDL_GUIDToString`.

The wheel code is the risky part. The SDK sets `SDL_JOYSTICK_RAWINPUT=0`
on purpose so DirectInput carries wheels and their force feedback (the
hints comment in `sdl/mod.rs`), and the haptic code drives constant,
damper, friction, gain and autocentre effects. Each wheel that works today
would need checking again, and the feeder's golden tests reviewed.

### Packaging and CI

- Windows: `packaging/sdl2.pins` fetches the official
  `SDL2-devel-2.32.10-mingw` package. The official SDL3 Windows packages
  are built without libusb, and without libusb the Switch 2 driver is left
  out. So the SDK would have to build SDL3 itself with libusb (in CI, with
  its own pin), and ship `libusb-1.0.dll` (LGPL-2.1, fine next to GPL-3.0
  as a separate DLL; `THIRD_PARTY.md` and the package allowlists change).
- Linux: this hub's CI installs Debian bookworm's `libsdl2-dev` and copies
  `libSDL2-2.0.so.0` into `dist/linux/lib`. Bookworm has no SDL3 package,
  so SDL3 would be built from source there too, or the CI image moved to a
  newer Debian.
- Every launcher on the SDK that enables `sdl` or `feeder` gets the change
  with the SDK update, and its own packaging changes with it.

### Behaviour that changes for players

- USB only. The reports below say SDL drives Switch 2 controllers over
  USB, not Bluetooth.
- Steam must let go of the controller: Steam Input off for the launcher's
  shortcut (or Steam closed). While Steam holds the USB interface, SDL
  cannot open it.
- Games that read controllers themselves see the raw pad again once SDL
  has woken it. ID8 would need `WAL_DINPUT_DISABLE=1` in its profile (a
  windowsarcadeloader patch here), and the other windowsarcadeloader games
  (ID6, ID7, Zero, THE ARCADE) should be checked for the same import.

## Not known yet

- Whether Windows lets libusb open the controller's vendor interface as
  is, or whether some PCs need a WinUSB driver installed (Zadig). Projects
  shipping this report it working without Steam, which points to no extra
  driver, but nobody has tried it on this PC.
- Whether turning Steam Input off for one shortcut is enough for Steam to
  release the controller, with Steam still running.
- How Linux behaves (libusb is usually there; the kernel's support for
  Switch 2 controllers was not checked).
- Whether `sdl2-compat` would be a cheaper first step: it is SDL2's API on
  top of SDL3, so a SDL3 built with libusb plus the compat `SDL2.dll` might
  bring the Switch 2 driver without changing SDK code. The SDK's wheel and
  haptic paths would still need the same checks.

## Suggested order

1. A small spike outside the SDK: a program on `sdl3-sys` with a SDL3
   built with libusb that only prints the Switch 2 Pro's inputs. Run it on
   Windows with Steam closed, over USB. This answers the libusb and driver
   questions before any SDK work.
2. Try `sdl2-compat` over that SDL3 with an unchanged launcher. If the pad
   and the wheels behave, the full API move can wait.
3. Otherwise, the SDK move to `sdl3-sys` in its own release, with the SDL3
   and libusb pins, then a hub update here with `WAL_DINPUT_DISABLE` for
   ID8 and a check in the real game recorded in `RUNTIME_NOTES.md`.

## Sources

- [Recompia #522: the Switch 2 Pro over USB needs SDL's libusb backend](https://github.com/Dittobyte/Recompia/issues/522)
- [Lichii #771: an SDL3 without libusb leaves out `SDL_hidapi_switch2`](https://github.com/zortos293/Lichii/issues/771)
- [dkb-pc-recomp #513: SDL3 built with libusb so Switch 2 pads start without Steam](https://github.com/Lucas-blip-png/dkb-pc-recomp/pull/513)
- [segarecomp #109: a pinned SDL build with libusb and a packaged libusb DLL](https://github.com/marinocg/segarecomp/pull/109)
- [Fritchii #6: SDL 3.4.20 with libusb linked in](https://github.com/Frizti/Fritchii/pull/6)
- [Recompia runtime README: `SDL_HIDAPI_LIBUSB_SHARED` and the LGPL libusb DLL](https://git.tardis.systems/mirrors/Recompia/src/branch/main/runtime/README.md)
- [GameInput #54: applications need libusb for Switch 2 controllers](https://github.com/microsoftconnect/GameInput/issues/54)
- [SDL's SDL2 to SDL3 migration guide](https://github.com/libsdl-org/SDL/blob/main/docs/README-migration.md)
