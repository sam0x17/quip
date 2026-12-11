// Regenerates reference-fuzzy.json from an installed upstream 1.8 coding agent package:
//   HOME="$(mktemp -d)" node reference-fuzzy.mjs <coding agent directory> > reference-fuzzy.json
// The cases are synthetic; nothing is read from the agent's configuration.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[2];
// Sibling packages share the agent package's scope and the first word of its name. Recorded
// package names write that word as `<name>`.
const agentName = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).name;
const [scope, agentBase] = agentName.split("/");
const prefix = agentBase.slice(0, agentBase.indexOf("-") + 1);
const sibling = (suffix) => join(root, "node_modules", scope, prefix + suffix);
const neutral = (name) => name.replace(`/${prefix}`, "/<name>-");
const tui = sibling("tui");
const source = join(tui, "dist/fuzzy.js");
const { fuzzyMatch, fuzzyFilter } = await import(pathToFileURL(source).href);

// IEEE 754 bits, so the Rust port is checked for bit-identical scores.
const bits = (value) => {
  const view = new DataView(new ArrayBuffer(8));
  view.setFloat64(0, value);
  return view.getBigUint64(0).toString(16).padStart(16, "0");
};

const pairs = [
  ["", "anything"],
  ["abc", "abc"],
  ["ABC", "abc"],
  ["abc", "ABC"],
  ["abc", "ab"],
  ["abc", "axbxc"],
  ["abc", "xxabc"],
  ["abc", "a-b-c"],
  ["ac", "abc"],
  ["opus", "openrouter openrouter/anthropic/claude-opus"],
  ["opus", "claude-opus-5-5"],
  ["sonnet", "claude-sonnet-5-5-20261001"],
  ["qwen", "oMLX qwen4-abliterated"],
  ["q4", "qwen4-abliterated"],
  ["gpt4", "openai 4gpt"],
  ["4gpt", "openai gpt4"],
  ["gpt4", "gpt-4"],
  ["o4", "4o-mini"],
  ["4o", "o4-mini"],
  ["mini4o", "4o-mini"],
  ["abc1", "1abcz"],
  ["llama", "llama.cpp qwen4-standard"],
  ["cpp", "llama.cpp qwen4-standard"],
  ["std", "llama.cpp qwen4-standard"],
  ["xyz", "llama.cpp qwen4-standard"],
  ["aa", "aaaa"],
  ["aba", "abababa"],
  ["model", "my_model:v2"],
  ["v2", "my_model:v2"],
  ["2", "a/b/2"],
  ["b", "a b"],
  ["b", "a\u0085b"],
  ["b", "a﻿b"],
  ["b", "a b"],
  ["é", "café-model"],
  ["É", "CAFÉ"],
  ["x", "\u{1F600}x"],
  ["\u{1F600}", "a\u{1F600}"],
  ["i", "İstanbul"],
  ["σ", "ΟΔΟΣ"],
  ["ς", "ΟΔΟΣ"],
  ["claude", "Claude claude-opus-5-5"],
  ["codex", "Codex gpt-6.2-sol"],
  ["sol", "Codex gpt-6.2-sol"],
  ["62", "Codex gpt-6.2-sol"],
];

const matches = pairs.map(([query, text]) => {
  const result = fuzzyMatch(query, text);
  return { query, text, matches: result.matches, score: result.score, bits: bits(result.score) };
});

const catalog = [
  "oMLX qwen4-abliterated",
  "oMLX qwen4-standard",
  "llama.cpp qwen4-abliterated",
  "llama.cpp qwen4-standard",
  "OpenAI-compatible primary",
  "OpenAI-compatible alternate",
  "claude claude-opus-5-5",
  "claude claude-sonnet-5-5",
  "claude claude-sonnet-5-5-20261001",
  "claude claude-haiku-5-5",
  "codex gpt-6.2-sol",
  "codex gpt-6.2-sol-mini",
  "openrouter openrouter/anthropic/claude-opus",
];
const queries = [
  "",
  "   ",
  "qwen",
  "qwen std",
  "omlx/qwen",
  "llama.cpp/abliterated",
  "claude/sonnet",
  "opus",
  "sol mini",
  "codex 62",
  "gpt6",
  "nothing-matches",
  "  claude   haiku  ",
  "a",
  "//",
  "c/c",
];
const filters = queries.map((query) => ({ query, items: catalog, expected: fuzzyFilter(catalog, query, (item) => item) }));

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const { name, version } = JSON.parse(readFileSync(join(tui, "package.json"), "utf8"));
console.log(JSON.stringify({
  generator: "reference-fuzzy.mjs",
  source: { package: neutral(name), version, file: "dist/fuzzy.js", sha256: sha256(source) },
  node: process.version,
  matches,
  filters,
}, null, 1));
