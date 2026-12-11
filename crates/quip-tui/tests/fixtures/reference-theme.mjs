// Regenerates reference-theme.json from an installed upstream 1.8.0 coding agent package:
//   HOME="$(mktemp -d)" node reference-theme.mjs <coding agent directory> > reference-theme.json
// The committed file was captured with Node v26.14.0 (its `node` field). The script needs
// module.registerHooks, which arrived in Node 22.15 and 23.5.
// Every case is synthetic. Theme documents are written to a temporary directory, loaded through
// the upstream file loader with its validator installed, and removed again. Nothing is read from the
// agent's configuration, and the environment variables that steer terminal detection are cleared first.
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import * as nodeModule from "node:module";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

if (typeof nodeModule.registerHooks !== "function") {
  throw new Error(`reference-theme.mjs needs module.registerHooks (Node 22.15, 23.5 or later); this is Node ${process.version}`);
}
const loaded = [];
nodeModule.registerHooks({
  load(url, context, next) {
    if (url.startsWith("file:")) loaded.push(fileURLToPath(url));
    return next(url, context);
  },
});

const agentDirs = Object.keys(process.env).filter((name) => name.endsWith("_CODING_AGENT_DIR"));
for (const name of ["COLORFGBG", "COLORTERM", ...agentDirs, "TERM_PROGRAM", "WT_SESSION"]) {
  delete process.env[name];
}

const root = process.argv[2];
// Sibling packages share the agent package's scope and the first word of its name. Recorded
// paths and package names write that word as `<name>`.
const agentName = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).name;
const [scope, agentBase] = agentName.split("/");
const prefix = agentBase.slice(0, agentBase.indexOf("-") + 1);
const sibling = (suffix) => join(root, "node_modules", scope, prefix + suffix);
const neutral = (path) =>
  path.split("/").map((part) => (part.startsWith(prefix) ? `<name>-${part.slice(prefix.length)}` : part)).join("/");
const tui = sibling("tui");
const themeDir = join(root, "dist/modes/interactive/theme");
const packageVersion = (dir) => JSON.parse(readFileSync(join(dir, "package.json"), "utf8")).version;
for (const dir of [root, tui]) {
  if (packageVersion(dir) !== "1.8.0") throw new Error(`expected version 1.8.0 in ${dir}`);
}

const load = (path) => import(pathToFileURL(path).href);
const colors = await load(join(tui, "dist/index.js"));
const themes = await load(join(themeDir, "theme.js"));
const { validateThemeJson } = await load(join(themeDir, "theme-schema.js"));
const { THEME_TOKENS } = await load(join(themeDir, "theme-tokens.js"));
themes.setThemeJsonValidator(validateThemeJson);

const message = (error) => (error instanceof Error ? error.message : String(error));
const ansi = (sequence) => {
  if (sequence === "\x1b[39m" || sequence === "\x1b[49m") return "default";
  const indexed = /^\x1b\[[34]8;5;(\d+)m$/.exec(sequence);
  if (indexed) return Number(indexed[1]);
  const rgb = /^\x1b\[[34]8;2;(\d+);(\d+);(\d+)m$/.exec(sequence);
  if (rgb) return rgb.slice(1, 4).map(Number);
  throw new Error(`unexpected escape sequence ${JSON.stringify(sequence)}`);
};
const hex = (value) =>
  Array.isArray(value) ? `#${value.map((channel) => channel.toString(16).padStart(2, "0")).join("")}` : value;

// Token metadata in THEME_TOKENS order.
const tokens = Object.entries(THEME_TOKENS).map(([name, { slot, fallback, description }]) => ({
  name,
  slot,
  fallback: fallback ?? null,
  description,
}));

// parseColor over hex, OKLCH, OKHSL and palette indexes, including range errors and gamut mapping.
const colorCases = [
  "#fff", "#FFF", "#000", "#123456", "#abcdef", "#ABCDEF", "#7f7f7f", "#808080", "#0a0b0c",
  "#12345", "#1234567", "#ggg", "fff", "#fff ", " #fff", "", "red", "rgb(1, 2, 3)", "ok",
  "oklch(0.5 0.1 120)", "oklch(50% 0.1 120)", "OKLCH(50% 0.1 120deg)", "oklch(0.7 0.15 30DEG)",
  "oklch( 0.6  0.2  250 )", "oklch(100% 0.3 150)", "oklch(0% 0 0)", "oklch(1 0 0)", "oklch(0 0.4 0)",
  "oklch(0.9 0.37 145)", "oklch(0.62 0.26 29)", "oklch(0.5 0.1 -30)", "oklch(0.5 0.1 720)",
  "oklch(.5 .1 .5e2)", "oklch(5e-1 1E-1 1.2e2)", "oklch(+0.5 0.1 +120)", "oklch(0.55 0.12 1.)",
  "oklch(0.5 0.1 120)", "oklch(0.5﻿0.1 120)", "oklch(0.5\u00850.1 120)",
  "oklch(101% 0.1 120)", "oklch(1.5 0.1 120)", "oklch(-0.1 0.1 120)", "oklch(0.5 -0.1 120)",
  "oklch(0.5 0.1)", "oklch(0.5,0.1,120)", "oklch(0.5 0.1 120", "oklch(0.5 0.1 1e999)",
  "oklch(1e999% 0 0)", "oklch(0.5 0.1 120)\n", "oklch(0.5 0.1 120rad)", "oklch(0.0000001 0 0)",
  "okhsl(234 3% 89%)", "okhsl(234 0.03 0.89)", "okhsl(295deg 50% 67%)", "OKHSL(83 88% 67%)",
  "okhsl(20 99% 63%)", "okhsl(0 0% 0%)", "okhsl(0 0% 100%)", "okhsl(-90 50% 50%)", "okhsl(450 50% 50%)",
  "okhsl(120 100% 50%)", "okhsl(120 1 0.5)", "okhsl(264 80% 40%)", "okhsl(264 79.9% 40%)",
  "okhsl(53 51% 24%)", "okhsl(200 101% 50%)", "okhsl(200 50% 101%)", "okhsl(200 -1% 50%)",
  "okhsl(200 50 50)", "okhsl(1e999 50% 50%)", "okhsl(200 50% 50%", "okhsl(200, 50%, 50%)",
  "okhsl(200 50%% 50%)", "okhsl(200 1e21% 50%)", "okhsl(200 0.0000001 50%)",
  0, 7, 8, 15, 16, 21, 59, 196, 231, 232, 244, 255, 256, -1, 1.5,
];
const colorResults = colorCases.map((value) => {
  try {
    const color = colors.parseColor(value);
    return {
      value,
      hex: colors.colorToHex(color),
      ansi256: ansi(colors.foregroundAnsi(color, "256color")),
      truecolor: hex(ansi(colors.foregroundAnsi(color, "truecolor"))),
      lightness: colors.colorToOklch(color).l,
    };
  } catch (error) {
    return { value, error: message(error) };
  }
});

// The built-in themes, resolved per token in both color modes.
const tokenNames = Object.keys(THEME_TOKENS);
const tokenAnsi = (theme, token) =>
  ansi(THEME_TOKENS[token].slot === "background" ? theme.getBgAnsi(token) : theme.getFgAnsi(token));
const resolve = (path) => {
  const indexed = themes.loadThemeFromPath(path, "256color");
  const truecolor = themes.loadThemeFromPath(path, "truecolor");
  return {
    name: indexed.name,
    appearance: indexed.ownAppearance ?? null,
    tokens: Object.fromEntries(
      // [256-color index, truecolor] per token; "default" is the terminal's own color.
      tokenNames.map((token) => [token, [tokenAnsi(indexed, token), hex(tokenAnsi(truecolor, token))]]),
    ),
  };
};
const builtins = Object.fromEntries(
  ["dark", "light"].map((name) => {
    const path = join(themeDir, `${name}.json`);
    const resolved = resolve(path);
    return [
      name,
      {
        // The `$schema` line names the upstream site, so it is left out here and in Quip's copies.
        source: readFileSync(path, "utf8").replace(/^\t"\$schema": .*\n/m, ""),
        ...resolved,
        hex: themes.getResolvedThemeColors(name),
        export: themes.getThemeExportColors(name),
      },
    ];
  }),
);

// Theme documents loaded from files through the upstream loader, so the BOM, JSON parsing, schema
// validation, variable resolution and color parsing all run as they do at startup.
const base = {
  name: "fixture",
  colors: Object.fromEntries(
    tokenNames.filter((token) => THEME_TOKENS[token].fallback === undefined).map((token, index) => [token, 16 + index]),
  ),
};
const withColors = (changes, extra = {}) => ({ ...base, ...extra, colors: { ...base.colors, ...changes } });
const without = (...tokens) => {
  const colors = { ...base.colors };
  for (const token of tokens) delete colors[token];
  return { ...base, colors };
};
const json = (value) => JSON.stringify(value);
const documents = [
  ["valid-minimal", json(base)],
  ["valid-bom", `﻿${json(base)}`],
  ["valid-full", json(withColors({ scrollbarTrack: "#101010", scrollbarThumb: "#202020", searchMatchBg: 52, searchMatchText: "#ffffff", thinkingMax: "okhsl(20 99% 63%)" }, { $schema: "https://example.invalid/theme.schema.json", appearance: "light" }))],
  ["valid-mixed", json(withColors({ accent: "oklch(0.7 0.15 300)", text: "", userMessageBg: "", selectedBg: "#334", muted: "okhsl(229 6% 67%)", dim: 244, error: 1, warning: "warn", success: "good" }, { vars: { warn: "#c90", good: "ok", ok: "okhsl(159 59% 67%)" } }))],
  ["float-var", json(withColors({}, { vars: { unused: 300.5 } }))],
  ["valid-dark-detected", json(withColors({ userMessageBg: "#101010", toolPendingBg: "#202020", toolSuccessBg: "#102010", toolErrorBg: "#201010", selectedBg: "#101020", customMessageBg: "#201020", text: "#e0e0e0", accent: "#c0a0ff" }))],
  ["valid-light-detected", json(withColors({ userMessageBg: "#f0f0f0", toolPendingBg: "#e0e0e0", toolSuccessBg: "#e0f0e0", toolErrorBg: "#f0e0e0", selectedBg: "#e0e0f0", customMessageBg: "#f0e0f0", text: "#202020", accent: "#6040a0" }))],
  ["valid-palette-only", json({ name: "palette", colors: Object.fromEntries(Object.keys(base.colors).map((token, index) => [token, index % 16])) })],
  ["valid-defaults-only", json({ name: "defaults", colors: Object.fromEntries(Object.keys(base.colors).map((token) => [token, ""])) })],
  ["valid-oklch-light", json(withColors(Object.fromEntries(Object.keys(base.colors).map((token) => [token, "oklch(0.9 0.02 250)"]))))],
  ["valid-name-newline", json({ ...base, name: "two\nlines" })],
  ["valid-unchecked-var", `{"name":"x","vars":{"a\\nb":true,"ok":"#123"},"colors":${json({ ...base.colors, accent: "ok" })}}`],
  ["valid-duplicate-key", `{"name":"first","name":"second","colors":${json(base.colors).slice(0, -1)},"accent":"#abc","accent":"#def"}}`],
  ["valid-var-number", json(withColors({ accent: "n", border: "m" }, { vars: { n: 196, m: "n" } }))],
  ["valid-var-default", json(withColors({ text: "d" }, { vars: { d: "" } }))],
  ["valid-var-chain", json(withColors({ accent: "a" }, { vars: { a: "b", b: "c", c: "d", d: "#123" } }))],
  ["unknown-token", json(withColors({ foo: "#fff" }))],
  ["unknown-top-level", json({ ...base, extra: 1 })],
  ["missing-tokens", json(without("accent", "text", "warning"))],
  ["missing-all-tokens", json({ name: "x", colors: {} })],
  ["missing-name", json({ colors: base.colors })],
  ["missing-name-and-colors", json({})],
  ["only-name", json({ name: "x" })],
  ["above-255", json(withColors({ accent: 256 }))],
  ["negative", json(withColors({ accent: -1 }))],
  ["float", json(withColors({ accent: 1.5 }))],
  ["negative-float", json(withColors({ accent: -1.5 }))],
  ["integer-float", json(withColors({ accent: 12345 })).replace("12345", "255.0")],
  ["negative-zero", json(withColors({ accent: 12345 })).replace("12345", "-0")],
  ["exponent-integer", json(withColors({ accent: 12345 })).replace("12345", "2.55e2")],
  ["huge-integer", json(withColors({ accent: 1e20 }))],
  ["boolean-token", json(withColors({ accent: true }))],
  ["null-token", json(withColors({ accent: null }))],
  ["object-token", json(withColors({ accent: {} }))],
  ["array-token", json(withColors({ accent: [] }))],
  ["appearance-string", json({ ...base, appearance: "dim" })],
  ["appearance-number", json({ ...base, appearance: 1 })],
  ["appearance-null", json({ ...base, appearance: null })],
  ["empty-name", json({ ...base, name: "" })],
  ["slashed-name", json({ ...base, name: "light/dark" })],
  ["slashed-name-other-errors", json({ ...base, name: "a/b", colors: 1 })],
  ["slashed-name-only", json({ name: "a/b" })],
  ["number-name", json({ ...base, name: 5 })],
  ["null-name", json({ ...base, name: null })],
  ["number-root", "5"],
  ["null-root", "null"],
  ["array-root", "[]"],
  ["string-root", '"theme"'],
  ["array-vars", json({ ...base, vars: [] })],
  ["boolean-var", json({ ...base, vars: { a: true } })],
  ["negative-var", json({ ...base, vars: { x: -3 } })],
  ["number-export", json({ ...base, export: 5 })],
  ["boolean-export", json({ ...base, export: { pageBg: true } })],
  ["unknown-export", json({ ...base, export: { foo: 1, cardBg: "#fff" } })],
  ["number-schema", json({ ...base, $schema: 5 })],
  ["array-colors", json({ ...base, colors: [] })],
  ["string-colors", json({ ...base, colors: "dark" })],
  ["error-cap", `{"zzz":1,"colors":${json({ ...base.colors, zzz: 1, aaa: 2, accent: 300, border: true })},"name":5,"aaa":2,"appearance":1,"vars":{"b":true,"a":1.5}}`],
  ["error-cap-tokens", json(withColors({ accent: true, border: true, borderAccent: true, borderMuted: true }))],
  ["error-cap-missing", json({ name: "x", colors: { accent: true, border: true, borderAccent: true, zzz: 1 } })],
  ["integer-like-keys", `{"name":"x","colors":{"accent":300,"2":1,"foo":2,"1":3,"10":4,"01":5}}`],
  ["missing-and-other", json({ ...without("accent", "text"), extra: true, colors: { ...without("accent", "text").colors, foo: 1, border: true } })],
  ["var-missing", json(withColors({ accent: "nope" }))],
  ["var-circular", json(withColors({ accent: "a" }, { vars: { a: "b", b: "a" } }))],
  ["var-self", json(withColors({ accent: "a" }, { vars: { a: "a" } }))],
  ["var-first-error", json(withColors({ border: "first", accent: "second" }))],
  ["var-before-color", json(withColors({ accent: "#xyz", border: "nope" }))],
  // `name in vars` also finds Object.prototype's members, unless the theme defines its own.
  ["proto-constructor", json(withColors({ accent: "constructor" }))],
  ["proto-to-string", json(withColors({ accent: "toString" }, { vars: { a: "#123" } }))],
  ["proto-proto", json(withColors({ border: "__proto__" }))],
  ["proto-chain", json(withColors({ accent: "a" }, { vars: { a: "hasOwnProperty" } }))],
  ["proto-own", `{"name":"x","vars":{"__proto__":"#123","valueOf":7},"colors":${json({ ...base.colors, accent: "__proto__", border: "valueOf" })}}`],
  ["color-invalid-hex", json(withColors({ accent: "#xyz" }))],
  ["color-invalid-word", json(withColors({ accent: "oklch(bad" }))],
  ["color-oklch-range", json(withColors({ accent: "oklch(1.5 0 0)" }))],
  ["color-okhsl-range", json(withColors({ accent: "okhsl(10 200% 50%)" }))],
  ["color-var-range", json(withColors({ accent: "v" }, { vars: { v: "okhsl(10 50% 200%)" } }))],
  ["color-foreground-first", json(withColors({ userMessageBg: "#bad", accent: "#xyz", selectedBg: "#qqq" }))],
  ["color-background", json(withColors({ userMessageBg: "#bad", selectedBg: "#qqq" }))],
  ["color-fallback-order", json(withColors({ thinkingMax: "#xyz", searchMatchBg: "#qqq" }))],
  // HTML export colors: hex and oklch() pass through verbatim, okhsl() and palette indexes become
  // hex, "" is unset, and any failure drops all three.
  ["export-literals", json({ ...base, export: { pageBg: "#abc", cardBg: "oklch(0.5 0.1 120)", infoBg: "#xyz" } })],
  ["export-indexes", json({ ...base, export: { pageBg: 0, cardBg: 15, infoBg: 255 } })],
  ["export-okhsl", json({ ...base, export: { pageBg: "okhsl(20 99% 63%)", cardBg: "OKHSL(83 88% 67%)", infoBg: "OKLCH(50% 0.1 120deg)" } })],
  ["export-vars", json({ ...base, vars: { page: "bg", bg: "#101010", card: 52, info: "okhsl(229 6% 67%)" }, export: { pageBg: "page", cardBg: "card", infoBg: "info" } })],
  ["export-partial", json({ ...base, vars: { none: "" }, export: { cardBg: "none", infoBg: "#123456" } })],
  ["export-empty", json({ ...base, export: {} })],
  ["export-missing-var", json({ ...base, export: { pageBg: "#fff", cardBg: "nope" } })],
  ["export-circular", json({ ...base, vars: { a: "b", b: "a" }, export: { pageBg: "#fff", infoBg: "a" } })],
  ["export-okhsl-range", json({ ...base, export: { pageBg: "#fff", infoBg: "okhsl(10 200% 50%)" } })],
  ["export-proto", json({ ...base, export: { pageBg: "#fff", cardBg: "toString" } })],
  ["export-unchecked-index", `{"name":"x","vars":{"a\\nb":300},"colors":${json(base.colors)},"export":{"pageBg":"#fff","cardBg":"a\\nb"}}`],
  ["parse-trailing-comma", `{"name":"x",}`],
  ["parse-truncated", `{"name":"x","colors":{`],
  ["parse-empty", ""],
  ["parse-not-json", "name: x"],
  ["parse-bom-twice", `﻿﻿${json(base)}`],
  // JSON that JSON.parse reads and serde_json refuses: a lone surrogate escape, a number beyond
  // f64, and nesting deeper than 128. Upstream accepts the surrogate in any string, and the other two
  // where the schema leaves the value unchecked; elsewhere it reports a schema error.
  ["quip-parse-surrogate", `{"$schema":"a\\ud800b","name":"x","colors":${json(base.colors)}}`],
  ["quip-parse-huge-number", `{"name":"x","vars":{"a\\nb":1e400},"colors":${json(base.colors)}}`],
  ["quip-parse-huge-number-checked", json(withColors({ accent: 12345 })).replace("12345", "1e400")],
  ["quip-parse-deep", `{"name":"x","vars":{"a\\nb":${"[".repeat(200)}${"]".repeat(200)}},"colors":${json(base.colors)}}`],
  ["quip-parse-deep-checked", `{"$schema":${"[".repeat(200)}${"]".repeat(200)},"name":"x","colors":${json(base.colors)}}`],
];
const tmp = mkdtempSync(join(tmpdir(), "reference-theme-"));
const documentResults = documents.map(([label, source]) => {
  const file = `${label}.json`;
  const path = join(tmp, file);
  writeFileSync(path, source);
  try {
    const ok = resolve(path);
    // getThemeExportColors finds a theme by name, so register this one while it is read.
    themes.setRegisteredThemes([themes.loadThemeFromPath(path, "truecolor")]);
    ok.export = themes.getThemeExportColors(ok.name);
    themes.setRegisteredThemes([]);
    return { label: file, source, ok };
  } catch (error) {
    return { label: file, source, error: message(error).split(`${tmp}/`).join("") };
  }
});
rmSync(tmp, { recursive: true });

// Theme settings and COLORFGBG.
const settingCases = [
  "", "dark", "light", "system", "solarized", " dark ", "light/dark", "light / dark", " /dark", "light/",
  "/", "/dark", "a/b/c", "light//dark", "a /b", "\tlight\t/\tdark\t", "﻿light/﻿dark",
  "\u0085light/dark", " light/dark　", "Light/Dark", "x/system",
];
const settings = settingCases.map((value) => ({
  value,
  auto: themes.parseAutoThemeSetting(value) ?? null,
  light: themes.resolveThemeSetting(value, "light") ?? null,
  dark: themes.resolveThemeSetting(value, "dark") ?? null,
}));
const colorFgBgCases = [
  null, "", "15;0", "0;15", "7;0", "0;7", "0;8", "0;6", "0;9", "default;default", "15;default;0",
  "15;default;12", "0;16", "0;99", "0;100", "0; 15 ", "0;07", "0;00", "0;-1", "0;1.0", "15", "0; 7",
  "0;﻿7", "0;\u00857", ";", "0;０", "0;7;", "0;7\n",
];
const colorFgBg = colorFgBgCases.map((value) => ({
  value,
  appearance: themes.detectColorFgBgTheme(value === null ? {} : { COLORFGBG: value }) ?? null,
}));

// detectTerminalTheme over reported background and foreground colors, with and without COLORFGBG.
// The upstream light/dark report (DEC mode 2031) is left out, since Quip never asks for it.
const rgb = (hex) =>
  hex === null ? undefined : { r: parseInt(hex.slice(1, 3), 16), g: parseInt(hex.slice(3, 5), 16), b: parseInt(hex.slice(5, 7), 16) };
const terminalCases = [
  [null, null, null], [null, null, "0;15"], [null, null, "15;0"], [null, null, "0;16"], [null, "#000000", "0;15"],
  [null, "#ffffff", null], ["#000000", null, null], ["#ffffff", null, null], ["#ffffff", null, "15;0"],
  ["#000000", null, "0;15"], ["#101015", "#e5e5e7", null], ["#f3f3f3", "#202020", null], ["#767676", "#898989", null],
  ["#757575", null, null], ["#767676", null, null], ["#777777", null, null], ["#757575", "#000000", null],
  ["#767676", "#ffffff", null], ["#777777", "#ffffff", null], ["#3a3a3a", "#000000", null], ["#c0c0c0", "#ffffff", null],
  ["#808080", "#828282", null], ["#808080", "#ffffff", null], ["#808080", "#000000", null], ["#5a5a5a", "#ffffff", null],
  ["#5a5a5a", "#000000", null], ["#fdf6e3", "#657b83", null], ["#002b36", "#839496", null], ["#1e1e1e", "#d4d4d4", "0;15"],
  ["#282a36", "#f8f8f2", null], ["#ffffff", "#ffffff", null], ["#000000", "#000000", "0;15"],
];
const terminal = terminalCases.map(([background, foreground, colorfgbg]) => ({
  background,
  foreground,
  colorfgbg,
  appearance: themes.detectTerminalTheme(
    { background: rgb(background), foreground: rgb(foreground) },
    undefined,
    colorfgbg === null ? {} : { COLORFGBG: colorfgbg },
  ),
}));

// Provenance: SHA-256 of every agent module that ran, and an aggregate digest per third-party package.
const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const sources = {};
const packages = {};
for (const path of [...new Set(loaded)].sort()) {
  const inside = relative(root, path);
  const packageModule = inside.startsWith("dist/") || relative(tui, path).startsWith("dist/");
  if (packageModule) {
    sources[neutral(inside)] = sha256(path);
    continue;
  }
  const match = /^(.*\/node_modules\/((?:@[^/]+\/)?[^/]+))\//.exec(path);
  if (!match) throw new Error(`unexpected module ${path}`);
  const entry = (packages[neutral(match[2])] ??= { version: packageVersion(match[1]), files: 0, hash: createHash("sha256") });
  entry.files += 1;
  entry.hash.update(`${relative(match[1], path)}\0${sha256(path)}\n`);
}
for (const name of ["dark.json", "light.json"]) {
  const path = join(themeDir, name);
  sources[relative(root, path)] = sha256(path);
}
const dependencies = Object.fromEntries(
  Object.entries(packages).map(([name, { version, files, hash }]) => [name, { version, files, sha256: hash.digest("hex") }]),
);

console.log(
  JSON.stringify(
    {
      generator: "reference-theme.mjs",
      oracle_version: "1.8.0",
      node: process.version,
      sources,
      dependencies,
      tokens,
      colors: colorResults,
      builtins,
      documents: documentResults,
      settings,
      colorfgbg: colorFgBg,
      terminal,
    },
    null,
    1,
  ),
);
