# Reader

When you open a book, Cadmus shows it in the **Reader**. How a book is loaded
depends on its type:

- [Reflowable books](reflowable.md) — EPUB and HTML. Text is laid out to fit
  your screen, font size, and margins.
- [Paged books](paged.md) — comics (CBZ) and other page-based files such as
  PDF. Each page is a fixed image or sheet.

## What stays in memory while you read

Cadmus uses two kinds of memory, depending on the book type:

1. **Screen pages (all books)** — Cadmus draws a page only when it needs to
   show it (or to prepare a neighbor). It does **not** pre-draw the whole book.
   At most **five** of those finished screen images stay in memory at once.
2. **HTML file layouts (reflowable only)** — the laid-out pages of each EPUB
   HTML file you have already opened. See [Reflowable books](reflowable.md).

### Screen pages in memory

Only the page you are on is required. Cadmus usually also keeps the pages around
it when they exist — **up to five** finished screen images total.
Pages outside that window are discarded from memory and drawn again if you
return to them.

In **fit-to-page** and **fit-to-width** zoom modes, Cadmus draws the pages around
the current one in the background after a turn: first the next page in the
direction you are reading, then the one behind you, then the second page ahead.
They are ready when you move again.

```mermaid
flowchart LR
  prev["Previous page<br/>(in memory)"] --- curr["Current page<br/>(in memory)"] --- next["Next page<br/>(in memory)"]
```

How Cadmus first opens the file still differs by mode:

```mermaid
flowchart TD
  open[Open a book] --> mode{Reading mode?}
  mode -->|Reflowable| reflow["Load HTML file list only<br/>then one HTML file<br/>when you reach it"]
  mode -->|Paged| paged["List pages only<br/>then decode one page<br/>when you view it"]
  reflow --> render["Keep up to 5<br/>screen pages in memory"]
  paged --> render
```

Details:

- [Reflowable books](reflowable.md)
- [Paged books](paged.md)

## Turning pages quickly

When you turn several pages in a row, showing each one in full quality can
hold you up. On Kobo devices with a MediaTek processor, such as the Libra
Colour, Cadmus can show them in plain black and white instead, and redraw the
last one in full quality about a second after you stop. This is off by default.
Turn it on with
[`reader.fast-page-turns`](../settings/index.md#readerfast-page-turns).

## Related settings

Shared reader options live under `[reader]` in
[Settings](../settings/index.md#reader), including what happens when you finish
a book, touch gestures, and screen refresh rates.
