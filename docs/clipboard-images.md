# Windows ↔ X11 clipboard images

The Windows desktop viewer and Linux X11 host negotiate bitmap clipboard
formats via the existing Message 21/22 / ClipboardRequest and
ClipboardResponse exchange. The original text-only RPCs and mobile, Mac,
native Wayland and Portal clipboard routes remain unchanged. File clipboard
formats, JPEG-only X11 selections, TIFF and other platforms are not supported
by this initial implementation.

- X11 advertises and consumes `image/png` (also accepts `image/x-png`).
- Windows uses predefined CF_DIB (8, 24-bit BI_RGB) or CF_DIBV5 (17,
  32-bit BGRA bitfields with alpha); names are omitted from offers for
  predefined formats. Incoming 24/32-bit DIBs and explicitly offered
  registered PNG are decoded to PNG. CF_DIB flattens transparency on white.
- X11 reads TARGETS only after owner-change events, prefers PNG when present
  otherwise UTF8_STRING, and uses bounded INCR transfers for large selections.
  It does not read the preexisting clipboard on connection.
- The 4.52.0.7792 official Windows viewer enforces sequential data block IDs
  starting at 1 (receiver 0x1411416D2); the existing 128 KiB rich clipboard
  blocks and per-peer state are retained. The local webrtc-rs transport has a
  262,144-byte message buffer. No new feature or permission is advertised.
- Limits: 50 MiB encoded data, 12 million pixels, max width/height 8192;
  individual block ≤128 KiB, bounded total blocks and transfer timeout.
  Images are decoded and converted away from the video encoder thread.
  Logs omit clipboard data and keys.

Validation: conversion/pixel/padding/malformed-input unit tests, one-based
multi-block image negotiation, real virtual WebRTC 128 KiB SCTP message, and
standalone X11 test using a disposable Xvfb display. Windows viewer ↔ Linux X11 image-paste acceptance was also
confirmed by a manual test.

```sh
cargo test --locked --features inproc-av clipboard
# Run only against an isolated Xvfb display, never the user's live desktop.
cc c_engine/clipboard.c c_engine/clipboard_image_test.c -lX11 -lXfixes -o /tmp/uu-clipboard-image-test
DISPLAY=:<isolated-xvfb-display> /tmp/uu-clipboard-image-test
```
