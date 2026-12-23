# rex-attach

A tiny tmux-like terminal client for [Rex](https://www.superlogical.com/rex), the terminal
multiplexer from Superlogical. Run it in the terminal you already use (Konsole, GNOME
Terminal, Alacritty, …) to attach to your Rex sessions, switch between sessions and tabs, and
detach, with tmux's keys.

It shows **one pane at a time**: the focused pane of the current tab, full screen. It isn't a
terminal emulator. It passes the pane's output straight to your terminal and types your keys
back into the pane, so colours, full-screen programs and your terminal's own fonts and
scrollback all just work.

Unofficial; not affiliated with or supported by Superlogical.

## Install

Linux, x86_64 or arm64 (glibc 2.35+):

```sh
arch=$(uname -m)   # x86_64 or aarch64
curl -fsSL https://github.com/avarant/rex-attach/releases/latest/download/rex-attach-$arch-linux.tar.gz \
  | tar -xz -C ~/.local/bin
```

Or build it from source with Rust 1.85+:

```sh
cargo install --locked --git https://github.com/avarant/rex-attach
```

rex-attach connects to this machine's Rex server (`$XDG_RUNTIME_DIR/rex/server.sock`), or to
`$REX_SERVER`, or to any Rex server on your tailnet with `-S` (see below).

## Use

```sh
rex-attach            # attach to your first session
rex-attach work       # attach to the session labelled "work" (or by ID)
rex-attach -S studio  # a Rex server on another device of your tailnet
```

### Other devices (Tailscale)

A Rex server with Tailscale turned on (`rex server tailscale on`) serves its sessions at
`https://<device>.<tailnet>.ts.net`. Give `-S` the device name, the full name, or the URL:

```sh
rex-attach -S studio work
rex-attach -S https://studio.tail1234.ts.net
```

A bare device name gets your tailnet's domain from `tailscale status`. Tailscale decides who
may connect, so there is nothing to sign in to. The server must speak Rex API revision 7 or
later (Rex from late October 2026 on).

Then, like tmux, press **Ctrl-b** followed by:

| Key | Does |
| --- | --- |
| `d` | detach (the session keeps running) |
| `w` | pick any tab in any session |
| `s` | pick a session |
| `n` / `p` | next / previous tab |
| `c` | new tab |
| `Ctrl-b` | send Ctrl-b to the program |

In the pickers: `j`/`k` or arrows to move, `1`–`9` to jump, Enter to switch, Esc to go back.

`exit` in the last tab of a session ends rex-attach. For everything else use the `rex`
command: `rex ls`, `rex new`, `rex kill`.

Tip: `alias ra=rex-attach`.

## Scripting

Other programs can list what's there and drive a running rex-attach. The
[Konsole sidebar](https://github.com/avarant/konsole-rex-sidebar) uses both:

- `rex-attach --tree` prints every session with its tabs and panes as JSON, named the way a
  person would (a pane's title or folder).
- Each running rex-attach listens on `$XDG_RUNTIME_DIR/rex-attach/<pid>.sock`, in a folder
  only you can open. Send one JSON line, read one back:

  ```
  {"status":true}                      → {"server","session_id","window_id","block_id"}
  {"switch":{"session_id":"…"}}        → {"ok":true}   (add "window_id" or "block_id")
  ```

## Good to know

- **The pane takes your terminal's size** while you're attached, as in tmux. Other clients
  watching the same tab (the Mac app, the iPhone) see it reflow.
- **Splits** made in another client show their focused pane only.
- **SSH hosts** and the labels from `rex hosts` aren't supported; use `-S` with a tailnet name.
- **Keys travel over the network** to a remote server, so typing has that round trip.
- If you attach while a full-screen program (vim, less) is open, the shell output from before
  it is missing once you quit it.

## How it works

Rex has a control API (a WebSocket with JSON) and a data stream per pane
(`rex.data.terminal.v1`). rex-attach uses the [`rexrs`](https://github.com/a10y/rexrs) crate
for the control API. For the data stream it skips the opening binary snapshot, redraws the
screen from Rex's `format` method (escape sequences your terminal understands), then passes
the pane's output through, minus Rex's in-band metadata. Keys go back through the pane's
`write` method; the prefix key is recognised in its plain, kitty-keyboard and modifyOtherKeys
forms, because programs such as Claude Code turn those keyboard modes on.

The data stream's format isn't documented; it was worked out from
[rex-rune](https://github.com/shuv1337/rex-rune) (MIT).

## License

MIT
