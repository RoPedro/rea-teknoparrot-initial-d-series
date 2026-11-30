# Card files: reading, checking and repairing them

How the save files of Initial D's cards were read and repaired by hand on
2026-11-29, written down for future card features (a card check in the
launcher, a repair button, a card backup history).

This covers Stage 6, 7 and 8 (RingEdge, windowsarcadeloader's card reader),
but only Stage 8 has been looked at. For where every game's saves live, see
the README, "Where things live". The incident itself is in
`docs/RUNTIME_NOTES.md`, "Initial D 8's card cut by Alt+F4".

## Where the card is

Windows paths below. On Linux, `~/.local/share/rea-initiald/` takes the
place of `%LOCALAPPDATA%\rea-initiald\`.

| File | What it is |
|---|---|
| `runtimes\id8\sv\card.ic` | The card the game uses (windowsarcadeloader's `sv\`) |
| `saves\id8\card.ic` | The launcher's copy. It is mirrored into `sv\` before each start and back after each exit; a file put here wins, even with an older timestamp |
| `…\card.ic.bak` | The card before its last save (`patches/wal/0009`), in both folders |
| `…\card.ic.tmp` | Only seen if the game was stopped during a save; never mirrored, safe to delete |
| `wal\run\ringedge\initial-d-arcade-stage-8\wal-ringedge.log` | windowsarcadeloader's log: every card command, and every card save with its counters |
| `runtimes\id8\session.log` | The launcher's log of the run (which `arcade-launcher.exe` ran, the exit, the saves written) |
| `runtimes\id8\Y\*.log`, `inid8Error.log` | The game's own logs (`seqUserEntry` → `seqCreateCard` = the card was turned down) |

The logs keep **only the last run**: each start overwrites them. Copy them
before starting the game again if a run went wrong.

`card.bin` is a different file. The log says `no sv\card.bin: blank card
inserted` on every start, and it has nothing to do with `card.ic`.

## The file

`card.ic` is the RFID chip's 2048 bytes, as is: 8-byte units, unit 0–15 a
header, then 15 pages of 128 bytes of player data (`rfid.rs`'s module doc in
windowsarcadeloader has the details).

| Offset | Bytes | What |
|---|---|---|
| `0x10` | 4 | `BML ` |
| `0x30` | 2 | counter 0, big-endian |
| `0x32` | 2 | counter 1 |
| `0x34` | 2 | counter 2 (`FFF0` on every card seen; never changes) |
| `0x36` | 2 | counter 3 |
| `0x40` | | the game's identifiers (`InitialD` + `AA 55` on a blank card) |
| unit 8, 9 (`0x40`, `0x48`) | 8 each | written at check-in (card inserted) |

A factory-blank card has every counter at `FFF0`. The counters go **down by
one per play**: on 2026-11-29 the owner's card went `FFE7` → `FFE6` →
`FFE5` over the day.

### What the game writes, and when

Read from `wal-ringedge.log` (`card: command D1 [...]`):

- **Card inserted (check-in)**: auth, then a read of every unit (`0D 00
  <unit>`), then `ED`, `8D 00 08`, `CD …`, `8D 00 09`, `CD …`, `F7`. The
  counters don't change. Nothing of the play is saved yet.
- **End of the play, on the total distance screen**: counter 0 down
  (`6D 00 C0`), the player data (`ED` / `8D` / `CD` per unit), counter 3
  down (`6D 00 03`), counter 1 down (`6D 00 30`), carrier off (`F7`). This
  is the only write of a play's progress: **every race since the card was
  inserted goes into it**.

So counters 0 and 1 differ only while the end-of-play write is on its way.
A file where they differ holds a write that was cut.

## Telling a good card from a cut one

The four counters, as `counter0 counter1 counter2 counter3`:

| Counters | Card |
|---|---|
| `FFE6 FFE6 FFF0 FFE6` | good: 0, 1 and 3 equal |
| `FFE7 FFE8 FFF0 FFE8` | cut after counter 0 (seen 17:23): the player data may be half-written |
| `FFE6 FFE7 FFF0 FFE6` | cut after counter 3 (seen 20:34): the player data was written, only counter 1 is missing |

The game turns down a cut card and offers a new one at the next start.

PowerShell, read only:

```powershell
$b = [IO.File]::ReadAllBytes("$env:LOCALAPPDATA\rea-initiald\runtimes\id8\sv\card.ic"); '{0:X2}{1:X2} {2:X2}{3:X2} {4:X2}{5:X2} {6:X2}{7:X2}' -f $b[48..55]
```

Git Bash / Linux, read only:

```sh
od -An -tx1 -j48 -N8 card.ic
```

## Repairing a cut card by hand

What was done twice on 2026-11-29, and what the game then accepted (the
check-in served it as a known card, with its progress):

1. **Close the game and the launcher.** The launcher copies the card on exit
   and could overwrite the fix.
2. **Back up** `runtimes\id8\sv` and `saves\id8`:

   ```powershell
   $B = "$env:LOCALAPPDATA\rea-initiald"; $K = "$B\mods\save-backup-$(Get-Date -f yyyyMMdd-HHmmss)"; New-Item -ItemType Directory $K | Out-Null; Copy-Item "$B\runtimes\id8\sv" "$K\sv" -Recurse; Copy-Item "$B\saves\id8" "$K\saves" -Recurse; $K
   ```

3. **Set counters 1 and 3 to counter 0's value**, in both copies (only when
   counter 0 is the lower one: that is the cut):

   ```powershell
   foreach ($f in "$env:LOCALAPPDATA\rea-initiald\runtimes\id8\sv\card.ic", "$env:LOCALAPPDATA\rea-initiald\saves\id8\card.ic") { $b = [IO.File]::ReadAllBytes($f); $b[50] = $b[48]; $b[51] = $b[49]; $b[54] = $b[48]; $b[55] = $b[49]; [IO.File]::WriteAllBytes($f, $b) }
   ```

   In a hex editor (HxD): make the pairs at `0x32` and `0x36` equal to the
   one at `0x30`.
4. **Read the counters again**: 0, 1 and 3 should now be equal.

If the game still turns the card down, the player data was cut too (more
likely when counter 3 was not down yet). Put back an older good card:
`card.ic.bak`, or a backup from step 2 of an earlier repair, in both
folders. It loses the plays since that card.

With `patches/wal/0009` a cut card should no longer be written: the file
keeps the card from before the interrupted play, and the log says
`card: a write is going on … keeps the last complete card`. A repair is
only needed for cards cut by a build without it (the released 0.6.7 and
older; `session.log`'s first line says which `arcade-launcher.exe` ran,
and a 0009 build logs `card: … written (counters …)` on each save).

## What a stop costs, with 0009

| How the game ends on the distance screen | Card |
|---|---|
| Alt+F4 | the game waits for the write (at most 30 s), then ends: the play is saved |
| The launcher's Stop, or a crash | the write is dropped whole: the card from before the play, that play's progress lost |

## Not known yet

- How long the end-of-play write takes (one unit per reader poll, about
  120 ms each).
- Whether the game or its server box keeps the play counter anywhere else
  and minds a card one play older (it accepted the repaired cards).
- Stage 6 and 7: same reader code, not run.

## Ideas for card features

- A card check in the launcher: read the counters before a start and offer
  `card.ic.bak` when 0 and 1 differ.
- The launcher's Stop waiting for the card write, the same way Alt+F4 does.
- Keep the logs of the last few runs, so a run that went wrong can still be
  read after the next start.
- A small history of card backups in `saves/id8/` (one per play).
