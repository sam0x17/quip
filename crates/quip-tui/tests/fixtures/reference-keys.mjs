// Regenerates reference-keys.json from an installed upstream 1.8.0 coding agent package:
//   HOME="$(mktemp -d)" node reference-keys.mjs <coding agent directory> > reference-keys.json
// The committed file was captured with Node v26.14.0 (its `node` field). The script needs
// module.registerHooks, which arrived in Node 22.15 and 23.5.
// Every case is synthetic. Keybinding documents are written to a temporary directory, loaded
// through the upstream file loader, and removed again. Nothing is read from the agent's
// configuration, and the environment variables that steer platform and terminal detection are
// cleared first. Upstream
// computes its default keys when its keybindings module loads, so the module is loaded once per
// platform with `process.platform` and the WSL variables set for that platform.
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import * as nodeModule from "node:module";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

if (typeof nodeModule.registerHooks !== "function") {
  throw new Error(`reference-keys.mjs needs module.registerHooks (Node 22.15, 23.5 or later); this is Node ${process.version}`);
}
const loaded = [];
nodeModule.registerHooks({
  load(url, context, next) {
    if (url.startsWith("file:")) loaded.push(fileURLToPath(url));
    return next(url, context);
  },
});

const steering = [
  ...Object.keys(process.env).filter((name) => name.endsWith("_CODING_AGENT_DIR")), "SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY", "TERM_PROGRAM", "WSLENV", "WSL_DISTRO_NAME",
  "WSL_INTEROP", "WT_SESSION",
];
for (const name of steering) delete process.env[name];

const root = process.argv[2];
// Sibling packages share the agent package's scope and the first word of its name. Recorded
// paths and package names write that word as `<name>`.
const agentName = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).name;
const [scope, agentBase] = agentName.split("/");
const prefix = agentBase.slice(0, agentBase.indexOf("-") + 1);
const sibling = (suffix) => join(root, "node_modules", scope, prefix + suffix);
const neutral = (path) =>
  path.split("/").map((part) => (part.startsWith(prefix) ? `<name>-${part.slice(prefix.length)}` : part)).join("/");
const tuiRoot = sibling("tui");
const packageVersion = (dir) => JSON.parse(readFileSync(join(dir, "package.json"), "utf8")).version;
for (const dir of [root, tuiRoot]) {
  if (packageVersion(dir) !== "1.8.0") throw new Error(`expected version 1.8.0 in ${dir}`);
}

const url = (path) => pathToFileURL(path).href;
const tui = await import(url(join(tuiRoot, "dist/index.js")));
const hints = await import(url(join(root, "dist/modes/interactive/components/keybinding-hints.js")));
const { InteractiveMode } = await import(url(join(root, "dist/modes/interactive/interactive-mode.js")));
const keybindingsPath = join(root, "dist/core/keybindings.js");

const realPlatform = process.platform;
const setPlatform = (platform) => Object.defineProperty(process, "platform", { value: platform, configurable: true });
const platforms = { linux: ["linux", {}], darwin: ["darwin", {}], wsl: ["linux", { WSL_DISTRO_NAME: "Ubuntu" }] };
// Run `body` with the upstream keybindings module evaluated for one platform. A query string gives
// each platform its own module instance; the other modules read the platform when they are called.
const withPlatform = async (name, body) => {
  const [platform, env] = platforms[name];
  setPlatform(platform);
  Object.assign(process.env, env);
  try {
    const module = await import(`${url(keybindingsPath)}?platform=${name}`);
    return await body(module);
  } finally {
    for (const key of Object.keys(env)) delete process.env[key];
    setPlatform(realPlatform);
  }
};
const keyList = (keys) => (keys === undefined ? [] : Array.isArray(keys) ? keys : [keys]);

// The upstream legacy keybinding names. The table is private to the module, so it is read from
// the module's source (hashed below) and each row is then checked through the module's own migration.
const keybindingsSource = readFileSync(keybindingsPath, "utf8");
const migrationBlock = /const KEYBINDING_NAME_MIGRATIONS = \{([\s\S]*?)\n\};/.exec(keybindingsSource);
if (!migrationBlock) throw new Error("KEYBINDING_NAME_MIGRATIONS not found");
const migrations = [...migrationBlock[1].matchAll(/^\s*(\w+): "([^"]+)",$/gm)].map(([, legacy, id]) => [legacy, id]);

// Keybinding documents, loaded through the upstream file loader. `user` is what upstream keeps
// from the file, in upstream order, and `changed` lists every action whose keys then differ from its defaults.
const fixture = {
  $schema: "https://example.invalid/keybindings.schema.json",
  "tui.editor.cursorUp": ["up", "ctrl+p"],
  "app.tools.expand": "ctrl+e",
  "tui.editor.cursorLineEnd": [],
  "app.message.dequeue": [],
  selectModel: "alt+m",
  expandTools: "ctrl+y",
  "app.interrupt": ["escape", "escape", "alt+c"],
  "tui.input.submit": "Enter",
  "app.unknown": "ctrl+u",
  "app.suspend": 5,
  "app.thinking.cycle": ["shift+tab", "esc"],
};
const json = (value) => JSON.stringify(value);
const documents = [
  ["fixture", json(fixture)],
  ["empty", "{}"],
  ["bom", `﻿${json({ "app.model.select": "alt+l" })}`],
  ["bom-twice", `﻿﻿${json({ "app.model.select": "alt+l" })}`],
  ["invalid-json", '{"app.model.select": "alt+l",'],
  ["empty-file", ""],
  ["array-root", '["ctrl+x"]'],
  ["null-root", "null"],
  ["string-root", '"ctrl+x"'],
  ["number-root", "5"],
  ["legacy-only", json({ cursorUp: "ctrl+u", newSession: "ctrl+shift+n" })],
  ["legacy-and-canonical", json({ cursorUp: "ctrl+u", "tui.editor.cursorUp": "ctrl+k" })],
  ["canonical-then-legacy", json({ "tui.editor.cursorUp": "ctrl+k", cursorUp: "ctrl+u" })],
  ["legacy-canonical-invalid", json({ "tui.editor.cursorUp": "Up", cursorUp: "ctrl+u" })],
  ["empty-list", json({ "app.interrupt": [], "tui.select.cancel": [] })],
  ["duplicates", json({ "app.interrupt": ["escape", "alt+c", "escape", "alt+c"] })],
  ["aliases-kept", json({ "app.interrupt": ["escape", "esc"], "tui.input.submit": ["enter", "return"] })],
  ["invalid-in-list", json({ "app.interrupt": ["escape", "Escape"] })],
  ["number-in-list", json({ "app.interrupt": ["escape", 1] })],
  ["nested-list", json({ "app.interrupt": [["escape"]] })],
  ["wrong-types", json({ "app.interrupt": 5, "app.clear": true, "app.exit": null, "app.suspend": {} })],
  ["empty-string", json({ "app.interrupt": "" })],
  ["schema-only", json({ $schema: 5 })],
  ["unknown-ids", json({ "app.sesion.new": "ctrl+n", app: { session: { new: "ctrl+n" } } })],
  ["proto-names", '{"__proto__": "ctrl+x", "toString": "ctrl+y", "constructor": "ctrl+z", "hasOwnProperty": "ctrl+w"}'],
  ["duplicate-entries", '{"app.exit": "ctrl+q", "app.exit": "ctrl+w"}'],
  ["user-conflict", json({ "app.session.new": "ctrl+l", "app.model.select": "ctrl+l" })],
  ["four-modifiers", json({ "app.session.new": "ctrl+shift+alt+super+n" })],
];
const tmp = mkdtempSync(join(tmpdir(), "reference-keys-"));
let counter = 0;
const loadDocument = (Manager, source) => {
  const path = join(tmp, `keybindings-${counter++}.json`);
  writeFileSync(path, source);
  return Manager.loadFromFile(path);
};
const resolveDocument = (module, source) => {
  const user = loadDocument(module.KeybindingsManager, source);
  const manager = new module.KeybindingsManager(user);
  const changed = {};
  for (const [id, definition] of Object.entries(module.KEYBINDINGS)) {
    const keys = manager.getKeys(id);
    if (json(keys) !== json([...new Set(keyList(definition.defaultKeys))])) changed[id] = keys;
  }
  return { user, changed };
};

// Values checked against the upstream keybinding schema, through the same file loader: a value is kept
// for an action only when the schema accepts it.
const grammarCases = [
  "a", "z", "0", "9", "ctrl+a", "shift+ctrl+alt+super+a", "super+alt+shift+ctrl+0", "escape", "esc", "enter", "return",
  "tab", "space", "backspace", "delete", "insert", "clear", "home", "end", "pageUp", "pageDown", "up", "down", "left",
  "right", "f1", "f9", "f10", "f12", "`", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/", "!", "@", "#", "$", "%",
  "^", "&", "*", "(", ")", "_", "+", "|", "~", "{", "}", ":", "<", ">", "?", "ctrl++", "ctrl+-", "alt+/", "shift++",
  "ctrl+shift+f", "alt+pageUp",
  "", "A", "ctrl+A", "Ctrl+a", "CTRL+A", "pageup", "PageUp", "pagedown", "Escape", "f0", "f13", "f1a", "ctrl+ctrl+a",
  "ctrl+shift+ctrl+a", "ctrl", "ctrl+", "+a", "ctrl+a+b", "meta+a", "cmd+a", "hyper+a", "option+a", "a ", " a",
  "ctrl + a", "ctrl-a", "é", "ab", "ctrl+ab", "shift+alt+ctrl+super+shift+a", "ctrl+shift+alt+super+hyper+a", "\"",
  "ctrl+\"", " ", "1+2", "ctrl+shift", "alt+++", "a\n", "\n", "ctrl+ ", "kpEnter", "backtick",
  ["a", "b"], [], ["a", "A"], ["a", ""], [1], ["a", ["b"]], 5, 1.5, true, false, null, {}, { key: "a" },
];
const grammar = await withPlatform("linux", (module) =>
  grammarCases.map((value) => ({
    value,
    accepted: Object.hasOwn(loadDocument(module.KeybindingsManager, json({ "app.session.new": value })), "app.session.new"),
  })),
);

// formatKeyText over key lists, as the upstream hints and /hotkeys show them.
const keyTextCases = [
  "ctrl+c", "alt+enter", "shift+alt+x", "alt+shift+x", "ctrl+/", "ctrl++", "alt+/", "alt+", "alt", "Alt+x", "ALT+x",
  "super+k", "escape/ctrl+c", "pageUp", "ctrl+pageDown", "f1", "", "/", "+", "++", "//", "alt+alt", "ctrl+shift+f/alt+f",
  "a/b/c", "option+x", "shift+tab", "ctrl+-", "ctrl+alt+]", "alt+up/alt+down", "enter", "ctrl+x/alt+x/super+x",
  "ctrl+alt+backspace", "é+x", "ctrl+shift+alt+super+a", "alt+left/ctrl+left/alt+b", "space", "!", "!!", "x+alt",
  "Ctrl+X/Alt+Y",
];
const keyText = {};
for (const platform of ["linux", "darwin"]) {
  setPlatform(platform);
  keyText[platform] = keyTextCases.map((key) => ({
    key,
    text: hints.formatKeyText(key),
    display: hints.formatKeyText(key, { capitalize: true }),
  }));
}
setPlatform(realPlatform);

// The upstream /hotkeys Markdown, captured from handleHotkeysCommand with a stand-in for the interactive
// mode that records what it adds to the chat.
const hotkeysFor = (manager) => {
  tui.setKeybindings(manager);
  const added = [];
  const stub = Object.create(InteractiveMode.prototype, {
    keybindings: { value: manager },
    session: { value: { extensionRunner: { getShortcuts: () => new Map() } } },
    chatContainer: { value: { addChild: (child) => added.push(child) } },
    ui: { value: { requestRender() {} } },
    getMarkdownThemeWithSettings: { value: () => ({}) },
  });
  InteractiveMode.prototype.handleHotkeysCommand.call(stub);
  const markdown = added.filter((child) => child.constructor.name === "Markdown");
  if (markdown.length !== 1) throw new Error("expected one Markdown block from /hotkeys");
  return markdown[0].text;
};

const keybindings = {};
const files = {};
const hotkeys = {};
for (const platform of Object.keys(platforms)) {
  await withPlatform(platform, async (module) => {
    const manager = new module.KeybindingsManager({});
    tui.setKeybindings(manager);
    // Every action in upstream order, with its default keys and the hint text derived from them.
    keybindings[platform] = Object.entries(module.KEYBINDINGS).map(([id, definition]) => ({
      id,
      defaults: keyList(definition.defaultKeys),
      description: definition.description,
      text: hints.keyText(id),
      display: hints.keyDisplayText(id),
    }));
    files[platform] = documents.map(([label, source]) => ({ label, source, ...resolveDocument(module, source) }));
    if (platform !== "wsl") {
      const user = loadDocument(module.KeybindingsManager, json(fixture));
      hotkeys[platform] = {
        defaults: hotkeysFor(manager),
        fixture: hotkeysFor(new module.KeybindingsManager(user)),
      };
    }
    if (platform === "linux") {
      for (const [legacy, id] of migrations) {
        const { config } = module.migrateKeybindingsConfig({ [legacy]: "x" });
        if (json(Object.keys(config)) !== json([id])) throw new Error(`migration ${legacy} does not reach ${id}`);
      }
    }
  });
}
rmSync(tmp, { recursive: true });

// Legacy terminal input. Each row is input that crossterm reads as one key event, written as the
// legacy bytes a terminal without CSI-u sends and as the CSI-u sequence for the same event; either
// may be absent. Upstream matches the legacy bytes with its CSI-u protocol off and the CSI-u sequence
// with it on, each with and without a Windows Terminal session.
const legacyKeys = [
  "backspace", "shift+backspace", "ctrl+backspace", "alt+backspace", "ctrl+alt+backspace", "h", "shift+h", "ctrl+h",
  "alt+h", "ctrl+alt+h", "space", "shift+space", "ctrl+space", "alt+space", "ctrl+\\", "ctrl+4", "ctrl+]", "ctrl+5",
  "ctrl+^", "ctrl+6", "ctrl+_", "ctrl+-", "ctrl+7", "ctrl+/", "ctrl+alt+\\", "ctrl+alt+4", "ctrl+alt+]", "ctrl+alt+5",
  "ctrl+alt+_", "ctrl+alt+-", "ctrl+alt+7", "a", "ctrl+a", "alt+a", "ctrl+alt+a", "p", "shift+p", "ctrl+p",
  "ctrl+shift+p", "shift+ctrl+p", "alt+p", "alt+shift+p", "tab", "shift+tab", "ctrl+tab", "alt+tab", "ctrl+i",
  "ctrl+alt+i", "enter", "return", "shift+enter", "ctrl+enter", "alt+enter", "ctrl+m", "ctrl+alt+m", "j", "ctrl+j",
  "escape", "esc", "alt+escape", "ctrl+[", "ctrl+alt+[", "left", "alt+left", "ctrl+left", "right", "alt+right", "up",
  "alt+up", "ctrl+up", "down", "alt+down", "b", "f", "n", "alt+b", "alt+f", "alt+n", "alt+shift+b", "alt+shift+f",
  "!", "shift+!", "1", "shift+1",
];
const legacyRows = [
  ["ctrl-h", "\x08", "\x1b[104;5u"],
  ["backspace", "\x7f", "\x1b[127u"],
  ["alt-backspace", "\x1b\x7f", "\x1b[127;3u"],
  ["ctrl-alt-h", "\x1b\x08", "\x1b[104;7u"],
  ["space", " ", "\x1b[32u"],
  ["ctrl-space", "\x00", "\x1b[32;5u"],
  ["alt-space", "\x1b ", "\x1b[32;3u"],
  ["ctrl-4", "\x1c", "\x1b[52;5u"],
  ["ctrl-5", "\x1d", "\x1b[53;5u"],
  ["ctrl-6", "\x1e", "\x1b[54;5u"],
  ["ctrl-7", "\x1f", "\x1b[55;5u"],
  ["ctrl-alt-4", "\x1b\x1c", "\x1b[52;7u"],
  ["ctrl-alt-5", "\x1b\x1d", "\x1b[53;7u"],
  ["ctrl-alt-7", "\x1b\x1f", "\x1b[55;7u"],
  ["ctrl-a", "\x01", "\x1b[97;5u"],
  ["ctrl-alt-a", "\x1b\x01", "\x1b[97;7u"],
  ["ctrl-p", "\x10", "\x1b[112;5u"],
  ["shift-p", "P", "\x1b[112;2u"],
  ["ctrl-shift-p", null, "\x1b[112;6u"],
  ["tab", "\t", "\t"],
  ["back-tab", "\x1b[Z", "\x1b[9;2u"],
  ["alt-tab", "\x1b\t", "\x1b[9;3u"],
  ["enter", "\r", "\r"],
  ["alt-enter", "\x1b\r", "\x1b[13;3u"],
  ["ctrl-j", "\n", "\x1b[106;5u"],
  ["escape", "\x1b", "\x1b[27u"],
  ["alt-b", "\x1bb", "\x1b[98;3u"],
  ["alt-f", "\x1bf", "\x1b[102;3u"],
  ["alt-p", "\x1bp", "\x1b[112;3u"],
  ["alt-n", "\x1bn", "\x1b[110;3u"],
  ["alt-shift-b", "\x1bB", "\x1b[98;4u"],
  ["alt-shift-f", "\x1bF", "\x1b[102;4u"],
  ["alt-left", "\x1b[1;3D", "\x1b[1;3D"],
  ["ctrl-up", "\x1b[1;5A", "\x1b[1;5A"],
  ["bang", "!", "!"],
  ["shift-bang", null, "\x1b[33;2u"],
];
const matched = (data, kitty, windowsTerminal) => {
  if (data === null) return null;
  tui.setKittyProtocolActive(kitty);
  if (windowsTerminal) process.env.WT_SESSION = "fixture";
  try {
    return legacyKeys.filter((key) => tui.matchesKey(data, key));
  } finally {
    delete process.env.WT_SESSION;
    tui.setKittyProtocolActive(false);
  }
};
const legacy = {
  keys: legacyKeys,
  rows: legacyRows.map(([label, bytes, csiu]) => ({
    label,
    bytes,
    csiu,
    legacy: { plain: matched(bytes, false, false), windows_terminal: matched(bytes, false, true) },
    kitty: { plain: matched(csiu, true, false), windows_terminal: matched(csiu, true, true) },
  })),
};

// Provenance: SHA-256 of every agent module that ran, and an aggregate digest per third-party package.
const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const sources = {};
const packages = {};
for (const path of [...new Set(loaded)].sort()) {
  const inside = relative(root, path);
  if (inside.startsWith("dist/") || relative(tuiRoot, path).startsWith("dist/")) {
    sources[neutral(inside)] = sha256(path);
    continue;
  }
  const match = /^(.*\/node_modules\/((?:@[^/]+\/)?[^/]+))\//.exec(path);
  if (!match) throw new Error(`unexpected module ${path}`);
  const entry = (packages[neutral(match[2])] ??= { version: packageVersion(match[1]), files: 0, hash: createHash("sha256") });
  entry.files += 1;
  entry.hash.update(`${relative(match[1], path)}\0${sha256(path)}\n`);
}
const dependencies = Object.fromEntries(
  Object.entries(packages)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([name, { version, files, hash }]) => [name, { version, files, sha256: hash.digest("hex") }]),
);

console.log(
  JSON.stringify(
    {
      generator: "reference-keys.mjs",
      oracle_version: "1.8.0",
      node: process.version,
      sources,
      dependencies,
      keybindings,
      migrations,
      grammar,
      keytext: keyText,
      files,
      legacy,
      hotkeys,
    },
    null,
    1,
  ),
);
