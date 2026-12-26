# Page turns, menus and the library

Results of the `page_turn` and `library` benchmarks, measured on 2026-12-26 on
an x86-64 cloud machine. They compare two versions of the code. They do not say
how long the same work takes on a Kobo, whose CPU is much slower, and they do
not include the panel update. The benchmarks are described in
[Benchmarks](../../benchmarks.md).

## Drawing

A page is 1264×1680 pixels at 32 bpp. A page turn clears the screen and then
draws the page.

| Case                             | Before  | After  |
| -------------------------------- | ------- | ------ |
| Clear the screen                 | 22.2 ms | 0.4 ms |
| Draw a color page                | 21.2 ms | 2.0 ms |
| Draw a color page, more contrast | 98.0 ms | 2.2 ms |
| Draw a gray page                 | 22.8 ms | 2.0 ms |
| Draw a gray page, more contrast  | 70.5 ms | 2.0 ms |
| Highlight a paragraph            | 5.0 ms  | 0.4 ms |
| Background of a large menu       | 11.9 ms | 0.2 ms |

The menu's "before" is the per-pixel path, which patterned fills still use.

## Library

The library holds 2000 books, and a page shows 8 of them.

| Case                                 | Before | After  |
| ------------------------------------ | ------ | ------ |
| First page, last opened first        | 58 ms  | 6.5 ms |
| First page, by title                 | 63 ms  | 2.5 ms |
| First page of a directory            | 62 ms  | 2.9 ms |
| Search for text                      | 115 ms | 19 ms  |
| Search for books with annotations    | 103 ms | 35 ms  |
| Jump to the next status change       | 130 ms | 9 ms   |

The home screen also ran the page query twice per refresh before; it now runs
once.
