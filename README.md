# pdf-pappy

A terminal PDF viewer for **iTerm2 on macOS**, built to work **inside tmux panes**. Pages are real inline images (iTerm2's OSC 1337 protocol), sized to the pane. Live reload is flicker-free, so it doubles as a LaTeX preview.

## Requirements

- macOS, iTerm2 ≥ 3.5 (use `--no-multipart` on older versions)
- Poppler: `brew install poppler` (provides `pdftoppm` and `pdfinfo`)
- tmux ≥ 3.3 with passthrough enabled. Add to `~/.tmux.conf`:

  ```tmux
  set -g allow-passthrough all
  set -g focus-events on     # lets pappy redraw after window switches / zoom
  ```

## Build

```sh
cargo build --release
cp target/release/pappy ~/.local/bin/   # or anywhere on $PATH
```

## Usage

```
pappy [OPTIONS] <FILE>

  -p, --page <N>          start at page N
      --dpi <DPI>         fixed base render DPI instead of fitting to the pane
      --no-watch          disable live reload
      --cell-size <WxH>   cell size in device pixels, e.g. 18x34
      --hidpi <F>         device-pixel multiplier (default: auto, 2× when cells look like points)
      --invert            start with dark-mode inversion
      --crop              start with margin auto-crop
      --pan-step <F>      pan distance per H/J/K/L press, fraction of the view [default: 0.1]
      --no-multipart      single-sequence image transfer (iTerm2 < 3.5)
```

### Keys

| Keys | Action |
|---|---|
| `l` `h` `→` `←` | next / previous page (`5l` = forward 5) |
| `j` `k` `↓` `↑` | next / previous page (one page fills the screen) |
| `g` *number* `Enter` | go to page (`12G` also works) |
| `gg` · `G` | top · bottom of page |
| `H` `J` `K` `L` | pan left / down / up / right, 10% of the view per press (`3J` = 3 steps; tune with `--pan-step`) |
| `0` · `$` | left · right edge of page |
| `z` | toggle fill-width ↔ fit-page |
| `o` · `O` (`+` · `-`) | zoom in · out (re-rasterized, always crisp) |
| `c` | auto-crop margins |
| `i` | invert colours (dark mode) |
| `r` | rotate 90° |
| `f` | full screen (hide status bar) |
| `t` | table of contents: `j`/`k` move, `Enter` jumps, `Esc` closes |
| `F` | follow a link: labels appear on visible links, type one (`Esc` cancels) |
| `Ctrl-O` · `Ctrl-I` (`Tab`) | jump back · forward (after links, contents, `g`*N* / *N*`G`) |
| `?` | help overlay |
| `Ctrl-R` | reload now (reloads are automatic) |
| `Ctrl-L` | redraw |
| `Ctrl-Z` | suspend |
| `q` `Esc` `Ctrl-C` | quit |
| `/` `n` `N` | reserved for search (not implemented yet; see ROADMAP) |

Bindings follow [tdf](https://github.com/itsjunetime/tdf)'s layout.

### Contents, links and jumping back

`t` and `F` need the PDF's outline and link annotations; for LaTeX that means `\usepackage{hyperref}`. Without it pappy says so in the status bar.

- Every jump (contents, internal link, `g`*N*, *N*`G`) puts the target heading, equation or bibliography entry at the **top of the view** and keeps your zoom. `Ctrl-O` returns to exactly where you were.
- Internal links (`\ref`, `\cite`, …) jump within the document. `http`, `https` and `mailto` links open with macOS `open` (your default browser). Other kinds (`file:`, links to other PDFs, scripts) are shown but never opened.
- Outline and links are re-read after every reload. Jumplist entries are kept as they are.

The status bar shows `file │ message … flags page/total zoom%`. A `…` means a render is in progress; the previous frame stays on screen until it finishes.

### VimTeX

```vim
let g:vimtex_view_method = 'general'
let g:vimtex_view_general_viewer = 'tmux split-window -h -l 45% pappy'
" or just run `pappy main.pdf` in a pane yourself — it reloads on every latexmk build
```

## How it behaves on reload

- Watches the file's directory (FSEvents) with a 150 ms debounce, so atomic replace-by-rename and in-place rewrites are both caught.
- Each valid version is **snapshotted** (an APFS clone, effectively free) and every render reads the snapshot. latexmk can never hand a renderer a half-written file.
- Validation means a `%%EOF` marker plus a successful `pdfinfo`. A broken or truncated file is retried at 150/300/600 ms. If it's still bad, the last good document stays on screen with `reload failed` in the status bar.
- Page, zoom, fit, pan, crop and invert are kept. If the document gets shorter, the page clamps to its new last page.
- The old image is never cleared. The new frame overwrites it in place once fully rendered.

## Troubleshooting

- **No image, only the status bar:** passthrough is off. pappy warns about this in the status bar. Run `tmux set -g allow-passthrough all`.
- **Blurry or oversized rendering:** cell size detection is off. Check `tmux display -p '#{client_cell_width}x#{client_cell_height}'`. If it shows 0, pass `--cell-size`; for a non-Retina display pass `--hidpi 1`.
- **Image vanished after switching tmux windows:** enable `focus-events on`, or press `Ctrl-L`.
- **Debug log:** `PAPPY_LOG=/tmp/pappy.log pappy file.pdf`.

## Design notes (tmux + iTerm2 gotchas)

- tmux writes passthrough bytes wherever the *outer* cursor happens to be, then resets its cursor state. So pappy queries the pane's absolute offset (`#{pane_left}`, `#{pane_top}`, plus the status line if it's on top) and carries an absolute cursor move **inside** the passthrough envelope.
- tmux drops cell writes that don't change its grid, and `EL`/`ED` on empty lines do nothing. Writing spaces over blank cells would therefore never erase an image. pappy alternates the clear character between a space and U+2800 (braille blank), so every clear really reaches iTerm2.
- No terminal queries are made, so nothing can hang behind tmux. Cell size comes from `TIOCGWINSZ` or CLI flags.

See `docs/SPEC.md` for the full spec and `ROADMAP.md` for deferred features.

## License

Copyright (C) 2026 Matthew Weaver

This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text.
