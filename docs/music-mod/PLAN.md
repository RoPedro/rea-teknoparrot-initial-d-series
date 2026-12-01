# Plan — "Additional Musics" mod for Initial D 8 Infinity

Status: **research + spike** (2026-11-29). The by-hand spike was heard in
the game (section 2) and then reverted; nothing is in the launcher yet, and
nothing ships until its effect is seen and recorded in `RUNTIME_NOTES.md`
(AGENTS.md).

## 1. What the dump shows (read from `D:\games\initial-d-arcade-stage8`)

Observed:

- All ID8 sound is **Microsoft XACT 3**: `data/SOUND/wnd/IniD8.xgs` (global
  settings), `data/SOUND/IniD8.xsb` (sound bank: cue names → sounds → wave
  indices, 419 KB) and `data/SOUND/IniD8.xwb` (wave bank, **1.5 GB**). The
  `wnd/*.xsb/xwb` pairs are the engine sounds of each car. The game names
  these paths itself (`SOUND/wnd/IniD8.xgs`, `SOUND/inid8` are strings in
  `InitialD8_GLW_RE_SBZZ_redumped_.exe`).
- `IniD8.xwb`: `WBND`, content version 45, tool version 43, bank flags
  `0x80001` (**streaming** bank + seek-tables flag), 11 302 entries of
  24 bytes, data segment at `0x42800`, 2048-byte alignment. Every entry is
  XACT ADPCM (MS-ADPCM); voices mono, music stereo.
- **The 20 race songs** are the 20 longest entries, wave indices
  **11147–11166**: stereo ADPCM, 44.1 kHz, 150–235 s, each with a loop
  region. Their cues in the XSB are `avex_01_breakin_out` …
  `avex_19_raise_up` and `avex_20_raise_up_ed` (ending version).
- **Stage-select previews**: 19 cues `select_avex_01_…` … `select_avex_19_…`
  plus `select01`, `select02`, `result01` — shorter entries (the 40–120 s
  ones around 11108–11145 and 11222–11257, mapping to be read from the XSB).
- **Which song plays is data, not code**: plain Shift-JIS ini files the
  game reads loose from `data/`:
  - `data/COURSE/COURSE_DATA.ini`: per course `SongForDay` / `SongForNight`
    = the `XX` of `AVEX_XX`.
  - `data/GAME/RIVAL_DATA.ini` (+ `utf8_jp_`/`utf8_cn_` variants):
    per rival `RaceBGMIndex` ("AVEX_01_xxxxx is 1").
- The exe has `BGMInfo`, `BGMIndex`, `BGMSelect`, `BGMSelector`,
  `BGMSEPath`, `BgmFadeOutTask`: the player's music choice (the View button
  cycling at stage select) is a selector over that index list.
- The music-select screen art is `data/ACROBATA/JP/CMN_bgm_select_n_D8.abd`
  / `.abr` (Sega's ACROBATA UI format): the song titles shown there are
  most likely baked into it.

What others did (web, 2026-11-29):

- Community BGM mods exist for ID8 (e.g. a YouTube "LOVEBITES – Swan Song
  … BGM Music Mod"), and idforums lists music packs for ID6/7/8 that
  **replace** songs and the select/result music; one pack's install note
  mentions `RIVAL_DATA.ini` in the game data folder. No source, tool or
  write-up of the method was found (idforums refuses automated reads).
- qiangqiang101's ID6/ID7 TeknoParrot launcher has a `BGMPlugin`, but it
  only plays an mp3 in the launcher's own window — not in the game.
- Tools that know the format: vgmstream (decodes XWB, MIT-like licence),
  DirectXTK's `xwbtool` / `WaveBankReader` (MIT, XWB writer and reader),
  `unxwb`. Useful for checking our output, not needed at run time.

Inference: replacing songs needs **no code injection** — only a modified
wave bank (and, optionally, edited ini files). Adding songs *beyond 20*
needs new cues in the XSB and the exe's BGM tables to grow, which is
reverse engineering (§5).

## 2. Approach: rebuild the wave bank per runtime, keep the dump untouched

The library is read-only; the runtime is a linkfarm (`rea_launcher::linkfarm`,
the `Policy` in `initiald-core::runtime`). With the mod on, the linkfarm
gets a **real file** for `data/SOUND/IniD8.xwb` instead of the link:

1. Copy the original bank's header and entry table (271 KB) and the whole
   data segment.
2. For each slot 11147–11166 that gets a player song: append the encoded
   song (2048-aligned) after the original data, then rewrite that entry's
   24 bytes — play offset/length, format word (channels, rate, block
   align), duration, loop region (whole song).
3. Same for the preview entry of each `select_avex_XX` cue: a 30–45 s cut of
   the same song (from about 25 % in, with a fade), so the View button
   previews what will play.
4. XSB untouched: cue → wave index stays, only the waves behind change.
5. Off → the link to the dump again (the linkfarm already restores links).

Cost: a 1.5 GB copy. Cache the built bank in the runtime folder, keyed by
the hash of (original bank size+mtime, song list, file sizes+mtimes,
encoder version); rebuild only when that changes. Build in the session's
setup stage with progress (`Reporter::setting_up`, like the first-start
restart). Later, if the copy hurts: a payload hook that serves a *virtual*
bank (patched header + original + sidecar) through the RingEdge payload's
existing `CreateFileW` hot patch — harder, because XACT streams with
overlapped, unbuffered reads.

### More than 20 songs in the folder

Phase 1 keeps the game's 20 slots and fills them from the folder:
**Shuffle** (a new pick of 20 on each Play) or **In order** (first 20 by
name). Songs left over wait for the next Play. This already gives "more
music" without touching the exe. A folder with fewer than 20 replaces that
many slots; the rest stay Sega's.

### Encoding

Pure Rust, in our tree, no ffmpeg:

- Decode: `symphonia` (MPL-2.0, GPL-compatible) for mp3 / flac / ogg
  vorbis / wav / m4a-aac.
- Resample to 44 100 Hz stereo: `rubato` (MIT).
- Loudness: normalise to about the level of Sega's songs (measure theirs
  once, store the target) — community packs warn that swapped songs come
  out too loud.
- Encode **MS-ADPCM** like the originals (our own ~200-line encoder,
  standard 7 coefficient pairs, same block size as the originals), so the
  bank stays about the same size. Fallback for the first spike: 16-bit PCM
  (format tag 0; ~42 MB per 4-minute song) to rule out encoder bugs.
- Check the output with vgmstream / `WaveBankReader` in tests: decode our
  rebuilt entries and compare with the source PCM.

### Spike findings (2026-11-29, Windows PC, 0.6.7)

- In our runtime, `data` is a **junction into the dump** (Windows), and the
  SDK linkfarm turns a "linked" *file* into a full copy on Windows. Writing
  the bank into `runtimes/id8/data/SOUND` would write into the dump; opening
  `data/SOUND` with the linkfarm would copy 1.5 GB on every layout change.
- Better route, used by the spike: **windowsarcadeloader's profile
  `files:`** with a nested key. `files: {data/SOUND/IniD8.xwb: <bank>}`
  makes `data` and `data/SOUND` real folders of links in *WAL's* run folder
  (`wal/run/ringedge/initial-d-arcade-stage-8`) and copies the bank there;
  the dump and our runtime stay untouched (checked: dump bank still
  1 500 944 384 bytes; run folder `data/SOUND` = `IniD8.xsb` copy, `wnd`
  junction, our 1 543 979 008-byte bank). Removing the key removes the file
  (`remove_stale`).
- So the feature needs **no linkfarm change**: the launcher builds the bank
  in its own folder and adds the `files:` line to `layer-id8.yaml`
  (`initiald-core::launch::wal_layer`). Cost left: WAL copies the bank into
  its run folder on each start (`rundir::build`, `fs::copy`): a candidate
  WAL patch is to hard-link a profile file when it is on the same volume.
- Spike tool: `docs/music-mod/spike` (a throwaway crate outside the
  workspace; commands `map`, `loud`, `song-level`, `build`, `build-cues`,
  `check`, `wav`). On Windows without LLD build it with `RUSTFLAGS=" "
  cargo build --release` (the repo's `.cargo/config.toml` asks for LLD).
  16-bit PCM in the replaced slots, all pointing at one copy of the song.
  Byte compare against the original: only the replaced entries and the
  data-segment length differ. Its `xact_volume_db` fit is wrong (0xB4 is
  0 dB); ignore that number.
- Sega's songs loop from after their intro (`loop=808832+8091520` for
  AVEX_01); ours loop whole. A loop start for player songs is a later
  option (e.g. skip the first N seconds).
- **Seen in the game** (owner, 2026-11-29): with all 20 slots replaced,
  every course, uphill and downhill, day and night, played the player's
  song; the music-select previews were still Sega's (separate waves).
- **Cue → wave map** (read from the XSB, `music-spike map`): every music
  cue is a complex sound with one clip and one play-wave event (infinite
  loop); the wave number is at clip + 9. Race songs are **not** in order:
  avex_01→11147, 02→11158, 03→11148, 04→11151, 05→11149, 06→11165,
  07→11153, 08→11150, 09→11155, 10→11160, 11→11166, 12→11152, 13→11156,
  14→11157, 15→11162, 16→11164, 17→11154, 18→11163, 19→11159,
  20 (`raise_up_ed`, a simple cue)→11161. Previews `select_avex_NN` are
  **mono** 24–38 s loops at 11167–11185 (01→11175 … 11→11167; same table
  in the tool's output). `select01`→11139, `select02`→11133,
  `result01`→11112. All music cues: category 1, volume 0xB4 (XACT's 0 dB).
- **Loudness** (`music-spike loud`, our MS-ADPCM decoder): Sega's race
  songs −10.1 … −12.6 dBFS RMS (about −11.4 on average), peaks at 0 dBFS;
  previews −5.1 … −8.5 (mono). The test FLAC: −10.7 dBFS RMS. A
  normalisation target of about −11.5 dBFS RMS fits the originals.
- A/B bank: only avex_01 + select_avex_01 replaced; pick "Break in Out"
  at music select to hear the player's song, any other song for Sega's.
- **Reverted (2026-11-29 17:36)** at the owner's request: in the A/B run
  (17:33) the game went `seqUserEntry` → `seqCreateCard` (a new card)
  although the reader served the card's chip (`card.ic`, UID A4E8334A);
  `card.ic` was not rewritten (still 17:23). **Not the mod**: the owner had
  closed the game on the distance screen at 17:23, during the card write;
  the chip's counters 0 and 1 differed (0xFFE7 / 0xFFE8), a cut write. The
  card was repaired by matching the counters, and `patches/wal/0009`
  (PR #16, `docs/CARD_FILES.md`) now saves only complete writes. Lessons
  for the feature all the same: back up
  `sv/card.ic` and `SRAM.bin` before any modded start; turning the mod off
  must also restore WAL's run folder (`data` back to a link, the bank's line
  out of `.wal-installed`), since a stale entry there could delete through a
  re-created link into the dump.
- `arcade-launcher show <dump>` **starts the game** in 0.6.7 (use
  `show <gameid>`), learnt the hard way.

## 3. Launcher: the Mods page

- **SDK change** (`sdk/docs/playbooks/sdk-change.md`): the hub draws
  **Play** and **Settings** for the selected game (`rea_launcher_ui::hub`
  `pages.rs`). Add a third button **Mods**, shown only when
  `HubBackend::mods(game)` returns `Some(ModsPage)`. A page of mod rows,
  each: title, one-line description, an on/off toggle, and optional fields.
  The folder field already exists (`widgets::folder_field` with
  `rea_launcher_win32::dialog::pick_folder` on Windows, zenity/kdialog on
  Linux), as does a page pattern (`ExtraPage` for Wangan's board files).
  Golden snapshot changes are expected and listed as a Migration item.
- **Here** (`initiald-launcher`): `mods.rs` with the ID8 mod list; first
  entry **Additional Musics**: toggle, folder (e.g. `~\Music\eurobeat`),
  order (Shuffle / In order), a line "23 songs found · 20 used per race"
  or what's wrong (no audio files, a file that won't decode).
- **Stored** in the game's settings file (`settings/id8.cfg`):
  `mod.music = on|off`, `mod.music.folder = …`, `mod.music.order = shuffle`,
  written with the same keep-the-player's-lines rules as the other rows.
- **On Play**: `session.rs` adds a setup stage "Preparing your music" that
  scans the folder, builds or reuses the bank, then hands the runtime to
  the loader as today. A failure stops the start with a sentence (which
  file, why), never a game with half a bank.
- Game knowledge (slot numbers, cue names, bank layout) goes in
  `initiald-core` (`music.rs`), keyed by the exe's SHA-256 — only the
  `ce8e3c35…` redumped exe's data was read; the `_dumped_` one shares the
  data folder.

## 4. Steps

| # | Step | Done when |
|---|---|---|
| 1 | **XWB/XSB reader** in `initiald-core`: parse header, entries, and the XSB's cue → wave table; dump the 20 songs and the previews to WAV with vgmstream to confirm the slot map | A test lists `avex_01…20` → wave indices from the real files; the WAVs play the right songs |
| 2 | **Spike, by hand**: replace one slot (AVEX_02, Akina's `SongForDay`) with a PCM song in a copied bank, run ID8 headless (Wine) and on the Windows PC | The song is heard in a race at Akina (recorded in `RUNTIME_NOTES.md`); loop and fade-out at the finish behave |
| 3 | Preview slot: same for `select_avex_02_…`, press View at stage select | The preview plays and cycling still works |
| 4 | MS-ADPCM encoder + decoder round-trip tests; symphonia decode; rubato; loudness | Slot replaced with ADPCM sounds the same as the PCM spike |
| 5 | Bank builder with cache + linkfarm swap (real file when on, link when off) | Turning the mod off gives back the dump's bank byte for byte |
| 6 | SDK: Mods button and page; release a tag; bump here | SDK tests + our golden snapshots updated |
| 7 | `mods.rs`, settings keys, session setup stage, errors | Folder pick → Play → a race with the player's song, on Windows and Linux |
| 8 | Docs: README section, `RUNTIME_NOTES.md` evidence, CHANGELOG | — |

## 5. Later / open questions

- **Song titles** on the music-select screen will still read Sega's titles.
  Options: leave them (say so in the Mods page), or study the ACROBATA
  `.abd/.abr` files to draw our own title plates (texture work).
- **True extra slots (more than 20 at once)**: new XSB cues (XSB writer),
  and the exe's `BGMInfo`/`BGMSelector` tables and count (REA on the exe:
  find the table the selector walks and its bound). Possibly a payload hook
  that maps an index > 20 to our cues. Only after Phases 1–7 work.
- Day/night and rival songs: editing `COURSE_DATA.ini` / `RIVAL_DATA.ini`
  in the runtime (real copies, like the bank) could let players pick a song
  per course. Small, data-only; a follow-up row.
- ID6 / ID7 (also XACT on RingEdge, same loader) are likely the same job
  with different slot maps — confirm once ID8 works.
- Never ship songs or game audio; the player brings their own files.
