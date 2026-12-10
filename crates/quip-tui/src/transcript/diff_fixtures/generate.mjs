// Regenerates the diff fixtures from Pi 1.8's own modules, offline:
//
//   FORCE_COLOR=3 node generate.mjs PI_PACKAGE_DIR
//
// PI_PACKAGE_DIR is an installed @earendil-works/pi-coding-agent 1.8, which
// bundles jsdiff 8.0.4. It writes word_diff.json (jsdiff's diffWords) and
// render.json (Pi's edit diff lines with their roles and inverse ranges,
// beside the unified patch Quip's edit tool would record for the same edit).
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const pi = process.argv[2];
if (!pi) throw new Error("usage: node generate.mjs PI_PACKAGE_DIR");
const load = (path) => import(pathToFileURL(join(pi, path)).href);
const Diff = await load("node_modules/diff/libesm/index.js");
const { renderDiff } = await load("dist/modes/interactive/components/diff.js");
const { initTheme, theme } = await load("dist/modes/interactive/theme/theme.js");
const { generateDiffString } = await load("dist/core/tools/edit-diff.js");
initTheme("dark");
const here = dirname(fileURLToPath(import.meta.url));

// A small deterministic generator, so the fixtures are stable.
let seed = 0x5eed;
const random = (n) => {
  seed = (seed * 1103515245 + 12345) % 2147483648;
  return seed % n;
};
const pick = (items) => items[random(items.length)];

const vocabulary = [
  "foo", "bar", "baz", "x1", "_tmp", "café", "naïve", "Ωmega", "世界", "🙂",
  " ", " ", " ", "  ", "\t", "   ", "　", " ",
  "(", ")", ".", ",", ";", "=", "->", "{", "}", "\"", "'", "—", "-", "+",
  "let", "fn", "return", "self", "0", "42", "­",
];
const phrase = (length) => Array.from({ length }, () => pick(vocabulary)).join("");
const mutate = (text) => {
  const tokens = text.match(/\S+|\s+/g) ?? [];
  const edits = 1 + random(3);
  for (let i = 0; i < edits; i++) {
    const at = random(tokens.length + 1);
    switch (random(4)) {
      case 0: tokens.splice(at, 1); break;
      case 1: tokens.splice(at, 0, pick(vocabulary)); break;
      case 2: tokens.splice(at, 1, pick(vocabulary)); break;
      default: tokens.splice(at, 0, " ", pick(vocabulary));
    }
  }
  return tokens.join("");
};

const words = [
  ["foo bar baz", "foo qux baz"],
  ["foo bar baz", "foo baz"],
  ["foo baz", "foo bar baz"],
  ["foo\nbar baz", "foo baz"],
  ["foo   bar baz", "foo  baz"],
  ["  let x = 1;", "  let y = 2;"],
  ["return a+b;", "return a + b;"],
  ["", "added"],
  ["removed", ""],
  ["same", "same"],
  ["   ", "  "],
  ["a b c d e", "e d c b a"],
  ["fn main() {", "pub fn main() -> Result<()> {"],
  ["naïve café", "naive cafe"],
  ["世界 hello", "世界  hello world"],
  ["x　y", "x y"],
  ["tab\there", "tab here"],
  ["trailing ", "trailing"],
  [" leading", "leading"],
  ["a.b.c", "a.c.b"],
];
for (let i = 0; i < 400; i++) {
  const old = phrase(1 + random(14));
  words.push([old, random(5) === 0 ? phrase(1 + random(14)) : mutate(old)]);
}
writeFileSync(
  join(here, "word_diff.json"),
  JSON.stringify(
    words.map(([old, now]) => ({
      old,
      new: now,
      changes: Diff.diffWords(old, now).map(({ value, added, removed }) => ({
        value,
        added: !!added,
        removed: !!removed,
      })),
    })),
    null,
    1,
  ) + "\n",
);

// Pi's colored lines as text, role and inverse byte ranges.
const roles = ["toolDiffAdded", "toolDiffRemoved", "toolDiffContext"];
const opening = Object.fromEntries(roles.map((role) => [theme.fg(role, "\u0001").split("\u0001")[0], role]));
const [inverseOn, inverseOff] = theme.inverse("\u0001").split("\u0001");
const parse = (line) => {
  const role = Object.entries(opening).find(([start]) => line.startsWith(start))?.[1];
  if (!role) throw new Error(`unknown role in ${JSON.stringify(line)}`);
  let text = "";
  const inverse = [];
  let rest = line;
  let start = null;
  while (rest.length) {
    if (rest.startsWith(inverseOn)) {
      start = Buffer.byteLength(text);
      rest = rest.slice(inverseOn.length);
    } else if (rest.startsWith(inverseOff)) {
      inverse.push([start, Buffer.byteLength(text)]);
      start = null;
      rest = rest.slice(inverseOff.length);
    } else if (rest.startsWith("\u001b[")) {
      rest = rest.slice(rest.indexOf("m") + 1);
    } else {
      const next = [...rest][0];
      text += next;
      rest = rest.slice(next.length);
    }
  }
  return { role, text, inverse };
};

// Quip's edit tool records similar's unified diff: `--- a/path`, `+++
// b/path`, and a range's count left out when it is 1.
const range = (start, count) => (count === 1 ? `${start}` : `${start},${count}`);
const unified = (old, now) => {
  const patch = Diff.structuredPatch("a/f", "b/f", old, now, "", "", { context: 4 });
  let text = "--- a/f\n+++ b/f\n";
  for (const hunk of patch.hunks) {
    text += `@@ -${range(hunk.oldStart, hunk.oldLines)} +${range(hunk.newStart, hunk.newLines)} @@\n`;
    for (const line of hunk.lines) text += `${line}\n`;
  }
  return { text, hunks: patch.hunks };
};
const countLines = (text) => text.split("\n").length;

const files = [];
const file = (lines) => Array.from({ length: lines }, (_, i) => `line ${i + 1} ${phrase(1 + random(6))}`);
const edits = [
  (lines) => { lines[random(lines.length)] = mutate(lines[random(lines.length)]); },
  (lines) => { const at = random(lines.length); lines[at] = mutate(lines[at]); },
  (lines) => { lines.splice(random(lines.length), 1 + random(3)); },
  (lines) => { lines.splice(random(lines.length), 0, ...file(1 + random(3))); },
  (lines) => { const at = random(lines.length); lines.splice(at, 2, mutate(lines[at] ?? ""), "inserted"); },
];
for (let i = 0; i < 300 && files.length < 60; i++) {
  const old = file(10 + random(40));
  const now = old.slice();
  for (let n = 0, count = 1 + random(3); n < count; n++) pick(edits)(now);
  const oldText = `${old.join("\n")}\n`;
  const newText = `${now.join("\n")}\n`;
  if (oldText === newText) continue;
  const { text, hunks } = unified(oldText, newText);
  const pi = renderDiff(generateDiffString(oldText, newText).diff).split("\n").map(parse);
  // Leave out the edits that meet the two recorded exceptions: Pi pads line
  // numbers to the longer file's line count, where Quip pads them to the last
  // line a hunk covers, and shows a final `...` only when more than four
  // lines follow the last change.
  const shown = hunks.flatMap((h) => [h.oldStart + h.oldLines - 1, h.newStart + h.newLines - 1]);
  const width = String(Math.max(countLines(oldText), countLines(newText))).length;
  if (String(Math.max(...shown)).length !== width) continue;
  const last = hunks[hunks.length - 1].lines;
  let trailing = 0;
  while (trailing < last.length && last[last.length - 1 - trailing].startsWith(" ")) trailing++;
  if ((trailing >= 4) !== (pi[pi.length - 1].text.trim() === "...")) continue;
  files.push({ patch: text, pi });
}
if (files.length < 40) throw new Error(`only ${files.length} render cases`);
writeFileSync(join(here, "render.json"), JSON.stringify(files, null, 1) + "\n");
console.log(`${words.length} word cases, ${files.length} render cases`);
