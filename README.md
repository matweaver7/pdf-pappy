# pdf-pappy

A PDF viewer for iTerm2, kitty and Ghostty that also works inside tmux, with flicker-free live reload and vim style navigation.

## Table of contents

- [Requirements](#requirements)
- [Installation](#installation)
  - [tmux (optional)](#tmux-optional)
  - [VimTeX](#vimtex)
- [Documentation](#documentation)
- [License](#license)

## Requirements

- A terminal with inline images, either:
  - iTerm2 ≥ 3.5 (older versions work with `--no-multipart`), or another terminal with iTerm2's protocol, such as WezTerm
  - kitty ≥ 0.28, Ghostty, or iTerm2 ≥ 3.7.7 (kitty graphics protocol with Unicode placeholders; preferred, as it's smoother)

  pappy picks the protocol from the environment; override it with `--protocol iterm|kitty`.
- Optional: tmux ≥ 3.3, to run pappy inside a tmux pane
- [Poppler](https://poppler.freedesktop.org/) (`pdftoppm` and `pdfinfo`)
- A Rust toolchain to build

## Installation

```sh
brew install poppler
cargo build --release
install -m 755 target/release/pappy ~/.local/bin/   # or anywhere on $PATH
```

Use `install` (or `rm` the old binary first) rather than `cp`: on macOS, overwriting an existing binary in place leaves it with a stale code signature, and it gets killed on launch (`zsh: killed`).

### tmux (optional)

pappy works directly in a supported terminal. To run it inside tmux, enable passthrough in `~/.tmux.conf`:

```tmux
set -g allow-passthrough all
set -g focus-events on     # lets pappy redraw after window switches / zoom
```

### VimTeX

```vim
let g:vimtex_view_method = 'general'
let g:vimtex_view_general_viewer = 'tmux split-window -h -l 45% pappy'
```

That snippet opens pappy in a tmux split. Without tmux, run `pappy main.pdf` in another terminal pane or tab. It reloads on every latexmk build.

## Documentation

Everything else lives in the [wiki](https://github.com/matweaver7/pdf-pappy/wiki):

- [Features](https://github.com/matweaver7/pdf-pappy/wiki/Features)
- [Quick start](https://github.com/matweaver7/pdf-pappy/wiki/Quick-start)
- [Usage and CLI options](https://github.com/matweaver7/pdf-pappy/wiki/Usage)
- [Keys](https://github.com/matweaver7/pdf-pappy/wiki/Keys)
- [Contents, links and jumping back](https://github.com/matweaver7/pdf-pappy/wiki/Contents-and-links)
- [Live reload](https://github.com/matweaver7/pdf-pappy/wiki/Live-reload)
- [Troubleshooting](https://github.com/matweaver7/pdf-pappy/wiki/Troubleshooting)
- [Design notes](https://github.com/matweaver7/pdf-pappy/wiki/Design-notes)

Press `?` inside pappy for the key reference.

## License

Copyright (C) 2026 Matthew Weaver

This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text.
