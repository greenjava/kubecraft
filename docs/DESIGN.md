# Kubecraft design guide

How the interface is put together, so new screens match the existing ones. The code is in
`crates/kubecraft/src/theme.rs` (tokens) and `crates/kubecraft/src/widgets.rs` (components).

## Tokens

- **Colours** come from `theme::Palette`, in a dark and a light version. Never write a literal
  colour in a screen. `primary` is for icons, markers and outlines; `primary_fill` is the
  surface that carries `text_on_primary`.
- **Text sizes** come from `theme::text`: `SMALL` 12, `DENSE` 13, `BODY` 14, `HEADING` 16,
  `TITLE` 20 and `DISPLAY` 28. Nothing is smaller than 12.
- **Radii** come from `theme::radius`: `CONTROL` for buttons, fields and highlighted rows,
  `CARD` for cards, menus and dialogs. Full-width rows are square.

The terminal keeps its own dark ANSI palette in both themes.

## Contrast

Text reaches at least 4.5:1 and outlines, icons and chart lines at least 3:1 (WCAG 2.2 AA),
in both themes. Tests in `theme.rs` and `charts.rs` check the palette on every surface, so add
new colours to them. Placeholders use `text_secondary`, not egui's faded default.

Colour never carries a meaning alone: statuses have a mark (`widgets::phase_emoji`,
`tone_text`), selected rows a bar, and constant chart lines a dash pattern.

## Emoji and icons

- **Emoji** say what something is: pages, sections, statuses, messages and the start of a text
  button. Each page has its own in `nav::emoji`, reused in the sidebar, the page title and the
  details drawer.
- **Phosphor icons** are for icon-only buttons and carets.
- Emoji come from the fonts bundled by egui's `monochrome_emoji_fonts` feature. They are drawn
  in one colour, tinted like the text beside them, so they follow the contrast rules. The fonts
  cover only part of Unicode; `every_emoji_has_a_glyph_in_the_bundled_fonts` fails on a missing
  one. List new shared emoji in `emoji::ALL`.
- Emoji stay in the code, not in the Fluent catalogs, and are left out of accessible names of
  the components below that set one.

## Components

| Need | Use |
| --- | --- |
| Page background, card, table card, inner row, editor box | `page_frame`, `card_frame`, `panel_frame`, `inset_frame`, `field_frame` |
| Title, count and controls above a list | `page_toolbar`, which wraps to two lines on narrow pages |
| Page title, section title, help text | `page_title`, `section_title`, `note` |
| Text button | `button` with `Default`, `Primary` (one per form or dialog) `Caution` (grants write access) or `Danger` (deletes) |
| Icon-only button | `icon_button`; its tooltip is its accessible name |
| Tabs and exclusive choices | `segment`, or `segment_filled` with `warning_fill` for a choice that grants write access |
| Menu that picks a value | `menu_choice`, which marks the current one |
| Search | `search_field` |
| One-line or framed message | `message`, `banner` |
| Waiting, nothing to show | `loading`, `empty_state` |
| Modal | `dialog` and `dialog_actions`: Cancel, then the main action at the far right |
| Navigation row, menu or list row, dock tab | `nav_row`, `list_row`, `dock_tab` |
| Resource table with sorting and selection | `table::Tables::show` with a `Table` and one `Row` per object |
| Other tables | `table_header`, `table_row`, `cell` |

## Keyboard and screen readers

- Every control can be reached with Tab and used with Enter or Space, and shows `focus_ring`.
- A hand-painted control reports its role and name with `widget_info`; the shared components
  already do. A target inside a row, such as a pin or a close button, is a control of its own.
- A sorted heading says its direction in its name, as not every platform reports the sort
  direction of a column. Lists of more than 200 rows only expose the rows near the visible ones.
- Escape closes dialogs, except while an action on several objects runs: that one has a Stop
  button. A click outside does not, so forms are not lost.
- Ctrl+K (Cmd+K on macOS) opens the search, except in a terminal, where shells use it.
- In the search the field keeps the focus: arrows move the selected line, which is announced as
  its active descendant.
