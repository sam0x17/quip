---
name: theme-authoring
description: Create, edit or add color themes for the Quip terminal, including where theme files go, how to pick one and how to check that it loads.
license: MIT
compatibility: Needs the quip CLI. Themes color only Quip's terminal client.
metadata:
  quip-role: builtin
  quip-skill-version: "1"
---

# Theme authoring

A Quip theme is one JSON file that colors the terminal chat. Only the terminal reads theme
files, so no daemon restart is ever needed. Beside this file are `dark.json` and
`light.json`, Quip's built-in themes exactly as Quip embeds them, and `theme.schema.json`,
a JSON schema of the format that describes every color role. Read them; never edit them.

`<config>` below is Quip's config directory: `$QUIP_CONFIG_HOME`, normally `~/.quip`.

After every change to a theme file, run `quip theme check <file>` and fix each problem it
reports before going on. It loads the file as the terminal does, prints the terminal's own
`[Theme conflicts]` text and exits 1 on any problem. While a theme is shown, a broken edit
shows nothing in the chat: the terminal keeps the last version that loaded until `/reload`,
which counts the problem below the header; Ctrl+O lists it under `[Theme conflicts]`.

## Where theme files go

The terminal reads theme files from these places, in this order:

1. The top-level `theme_paths` list in settings: files, or folders of `.json` files, kept
   elsewhere. A relative entry starts at `<config>`, and `~` is the home directory.
2. `<config>/themes/<name>.json`. Put new themes here, each file named after the theme's
   `name`. Create the folder if it is missing.
3. `themes` in the compatible agent directory, which another coding agent also reads. Quip
   shows paths there by that label.

`quip --theme PATH` also loads a file or folder for one run. When two files define one name,
the first in this order wins and the others are skipped, so give a new theme a name no other
theme uses. `quip theme check` without a path lists every theme file the terminal loads,
by theme name. The terminal finds new and renamed files when it starts or at `/reload`.

## Choosing a theme

- `/settings`, then Appearance, then Theme, lists every theme the terminal found and previews
  the highlighted one. Its **automatic** entry picks one theme for a light terminal and one
  for a dark one. The user does this in the chat; you cannot press keys there.
- `quip settings set appearance.theme <name>`, or `<light>/<dark>` for a pair, saves the
  choice. If it reports that the settings file is absent, run `quip settings init` first. The chat applies it at `/reload`, which the user types, or in a new terminal.
  `quip settings set appearance.theme --unset` returns to `system`, the theme generated from
  the terminal's own colors.
- `quip --use-theme <name>` uses a theme for one run without saving it.

Run `quip theme check` without a path after saving: it also checks the saved setting. A name
that does not load falls back to `system` with `Failed to load theme "<name>": <reason>`.

## File format

```text
{
  "name": "ocean",
  "appearance": "dark",
  "vars": { "deep": "#0b3d5c", "foam": "okhsl(200 40% 85%)" },
  "colors": { "accent": "foam", "selectedBg": "deep", "text": "", ...every required role },
  "export": { "pageBg": "deep" }
}
```

- The keys are `name` and `colors`, both required, and the optional `appearance`, `vars`,
  `export` and `$schema`, a string Quip ignores. Any other key, at the top or in `colors` or
  `export`, is an error. JSON has no comments. The file is UTF-8, at most 256 KiB.
- `name`: not empty, without `/` (the theme setting uses `/` between a light and a dark
  name), at most 1024 bytes. `system` is reserved, so a theme of that name is never used. A
  theme named `dark` or `light` replaces Quip's built-in theme of that name.
- `appearance`: `"dark"` or `"light"`, the terminal background the theme is made for.
- `vars`: named colors. A value in `colors`, `export` or `vars` that is not one of the color
  forms below names a variable, and chains of variables are followed. A missing name
  (`Variable reference not found: <name>`) or a cycle is an error.
- `colors`: one value per color role, below.
- `export`: optional `pageBg`, `cardBg` and `infoBg` colors for HTML exports. Quip only
  checks that each is a string or an integer from 0 to 255; it ignores a bad reference or
  color there without a note, and does not use them yet.

A color is one of six forms:

- `"#rrggbb"` or `"#rgb"`, hex;
- `"okhsl(H S L)"`: H in degrees, S and L from 0 to 1 or as percentages, as the built-in
  themes write colors, such as `"okhsl(232 54% 67%)"`;
- `"oklch(L C H)"`: L from 0 to 1 or a percentage, C at least 0, H in degrees;
- an integer from 0 to 255, a 256-color palette index, of which 0 to 15 follow the user's
  terminal palette;
- `""`, the terminal's own foreground or background.

A terminal without truecolor shows hex, `okhsl` and `oklch` colors as the nearest
256-color entry.

## Color roles

Roles ending in `Bg` color the cells behind text; the others color text. Every role is
required except those marked optional, which take the named role's color when left out.

- Text and states: `accent`, `border`, `borderAccent`, `borderMuted`, `success`, `error`, `warning`, `muted`, `dim`, `text`, `thinkingText`
- Fullscreen scrollbar: `scrollbarTrack` (optional, defaults to `muted`), `scrollbarThumb` (optional, defaults to `text`)
- Selection and transcript search: `selectedBg`, `searchMatchBg` (optional, defaults to `selectedBg`), `searchMatchText` (optional, defaults to `text`)
- User and custom messages: `userMessageBg`, `userMessageText`, `customMessageBg`, `customMessageText`, `customMessageLabel`
- Tool boxes: `toolPendingBg`, `toolSuccessBg`, `toolErrorBg`, `toolTitle`, `toolOutput`
- Markdown: `mdHeading`, `mdLink`, `mdLinkUrl`, `mdCode`, `mdCodeBlock`, `mdCodeBlockBorder`, `mdQuote`, `mdQuoteBorder`, `mdHr`, `mdListBullet`
- Diffs in tool output: `toolDiffAdded`, `toolDiffRemoved`, `toolDiffContext`
- Syntax highlighting: `syntaxComment`, `syntaxKeyword`, `syntaxFunction`, `syntaxVariable`, `syntaxString`, `syntaxNumber`, `syntaxType`, `syntaxOperator`, `syntaxPunctuation`
- Editor border by thinking level: `thinkingOff`, `thinkingMinimal`, `thinkingLow`, `thinkingMedium`, `thinkingHigh`, `thinkingXhigh`, `thinkingMax` (optional, defaults to `thinkingXhigh`)
- Editor border in bash mode: `bashMode`

`theme.schema.json` gives each role's description.

## Create a theme

1. Choose a name that is not `system`, `dark` or `light`, and that no theme
   `quip theme check` lists already has.
2. Copy `dark.json` or `light.json`, whichever is closer to the look wanted, from this
   skill's folder to `<config>/themes/<name>.json`, and set `name`.
3. Change `vars` first, then any role that needs its own color. Keep every text role
   readable on each background it is drawn over: `userMessageBg`, `customMessageBg`,
   `selectedBg`, `searchMatchBg` and the three tool box backgrounds.
4. Run `quip theme check "$QUIP_CONFIG_HOME/themes/<name>.json"` until it finds no
   problems.
5. Tell the user to type `/reload` and choose the theme, as Choosing a theme says, or save
   the choice for them if they asked.

## Modify a theme

1. Find its file with `quip theme check`. The built-in `dark` and `light` have none: copy
   one, as Create a theme says, keeping its name to replace the built-in or giving it a new
   one.
2. Edit the file in place and keep `name`, so the settings that choose the theme still find
   it. Write the whole file in one step, as valid JSON.
3. Run `quip theme check <file>`.
4. While a theme is shown, the terminal watches `<name>.json` in `<config>/themes`, or in
   the compatible agent directory's `themes` when `<config>` has none, and repaints within
   a second of a change that loads. A theme named `dark` or `light`, and a file elsewhere,
   such as in `theme_paths`, show changes only after `/reload`; `quip theme check` says
   when.

Another coding agent also reads the compatible agent directory's themes. Edit a theme there
only if the user asks; otherwise copy it to `<config>/themes` under a new name.

## Add a theme file

- To install a theme file the user gives you, copy it to `<config>/themes/<name>.json`,
  named after the `name` inside it, and check it.
- To use a folder of themes kept elsewhere, such as in a dotfiles repository, add it to
  `theme_paths` rather than copying: `quip settings set theme_paths '["~/dotfiles/themes"]'`.
  That replaces the list, so keep the entries `quip settings show` lists. The terminal reads
  the new list at `/reload`.
- Then run `quip theme check <path>`.
