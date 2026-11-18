# dl

A terminal downloader that keeps going. Add as many URLs as you like, watch them download side by side, and quit whenever: unfinished downloads pick up where they left off next time you run `dl`.

It's a [Ratatui](https://ratatui.rs) front end for [aria2](https://aria2.github.io), which does the downloading.

```
 dl   2 active · 0/3 done · 11.8 MiB/s  → /home/you/Downloads
┌──────────────────────────────────────────────────────────────────────────────────────────────┐
│ status    file                       progress                  size                  speed   │
│▌↓ active  big1.bin                   ━━━━━━━━━━━━━━━━━━   7%   20.7 MiB / 300.0 MiB  5.9 MiB/s│
│ ✗ failed  missing.bin  not found (404)                         0 B                           │
│ ↓ active  big2.bin                   ━━━━━━━━━━━━━━━━━━  10%   20.9 MiB / 200.0 MiB  5.9 MiB/s│
└──────────────────────────────────────────────────────────────────────────────────────────────┘
 a add  p pause  P pause all  x remove  r retry  c clear done  q quit
```

## Install

You need `aria2c` on your `PATH` (`pacman -S aria2`, `apt install aria2`, `brew install aria2`).

```sh
cargo install --git https://github.com/bee-san/dl
```

## Use

```sh
dl                          # open the TUI (and resume anything unfinished)
dl URL [URL...]             # open it with these URLs added
dl -d DIR URL...            # save into DIR instead of ~/Downloads
dl -i urls.txt              # add every URL in a file (one per line, # for comments)
```

| key | does |
| --- | --- |
| `a` | add URLs; paste several at once, separated by spaces or newlines |
| `p` / space | pause or resume the selected download |
| `P` | pause or resume everything |
| `x` | remove the selected download (asks first if it's still running; the partial file stays on disk) |
| `r` | retry a failed download now |
| `c` | clear finished downloads from the list |
| `j` `k` / arrows | move |
| `q` | quit; unfinished downloads are saved |

Pasting a URL while the list is focused adds it straight away.

## How it copes with bad connections

- Partial files are always resumed, never restarted or renamed to `file.1.bin`.
- Each download uses up to 8 connections, and up to 5 downloads run at once.
- A connection slower than 1 KiB/s is treated as stalled and reopened.
- aria2 retries network errors on its own without limit. If it still gives up, `dl` adds the download again after 5, 10, 20, 40, 80, 160 and then every 300 seconds.
- Errors that retrying can't fix (404, authorization failed, disk full, file already exists) are shown in red and not retried.

The session is kept in `$XDG_STATE_HOME/dl/session` (normally `~/.local/state/dl/session`). Only one `dl` runs at a time; open the running one and press `a` to add more.
