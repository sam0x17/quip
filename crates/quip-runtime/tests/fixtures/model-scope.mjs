// Regenerates model-scope.json, the expected `--models` scopes, from the
// reference CLI's installed 1.8 package:
//   HOME="$(mktemp -d)" LANG=en_US.UTF-8 \
//     node model-scope.mjs <package directory> > model-scope.json
// The catalog is the synthetic one model-resolution uses, every provider
// counts as authenticated (Quip has no unusable models), and nothing reads a
// configuration or a network.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[2];
const source = join(root, "dist/core/model-resolver.js");
const { resolveModelScopeFromModels } = await import(pathToFileURL(source).href);

const model = (provider, id, name = id, reasoning = true) => ({ provider, id, name, reasoning, api: "openai-completions" });
const models = [
  model("oMLX", "qwen4-abliterated", "Qwen4 35B A3B Uncensored (8-bit)"),
  model("oMLX", "qwen4-standard", "Qwen4 35B A3B (8-bit)"),
  model("llama.cpp", "qwen4-standard"),
  model("OpenAI-compatible", "primary"),
  model("OpenAI-compatible", "alternate", "Alternate Endpoint Model", false),
  model("OpenAI-compatible", "zai/glm-5"),
  model("OpenAI-compatible", "bracketed-model[1m]"),
  model("OpenAI-compatible", "model:with:colons"),
  model("OpenAI-compatible", "deepseek-v4-pro:high"),
  model("OpenAI-compatible", "Mixed_Case-Model"),
  model("claude", "claude-opus-5-5", "Claude Opus 5.5"),
  model("claude", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
  model("claude", "claude-sonnet-5-5-20261001", "Claude Sonnet 5.5 (2026-10-01)"),
  model("claude", "claude-haiku-5-5-latest", "Claude Haiku 5.5"),
  model("claude", "claude-haiku-5-5-20260901", "Claude Haiku 5.5 (2026-09-01)"),
  model("codex", "gpt-6.2-sol", "GPT-6.2 Sol"),
  model("codex", "gpt-6.2-sol-mini", "GPT-6.2 Sol Mini"),
  model("codex", "gpt-6.2-sol-20261101"),
  model("codex", "shared-id"),
  model("claude", "shared-id"),
  model("gateway", "model-x"),
  model("gateway/eu", "model-x"),
  model("gateway/eu", "model-y"),
  model("relay/eu", "model-z"),
  model("relay", "model-z"),
  model("OpenAI-compatible", "tagged{beta}"),
];

// Each case is one `--models` value after it is split on commas.
const scopes = [
  // References: fuzzy matches, aliases, levels, ambiguity and misses.
  ["sonnet"],
  ["sonnet:high", "haiku:low"],
  ["sonnet:bogus"],
  ["sonnet:bogus:high"],
  ["shared-id"],
  ["shared-id:low"],
  ["qwen4-standard"],
  ["omlx/qwen4-standard:medium"],
  ["model:with:colons:medium", "deepseek-v4-pro:high"],
  ["alternate:high", "primary:off"],
  ["nosuch", "nosuch:high"],
  ["Claude Opus"],
  // A model matched again keeps the level it was first added with.
  ["sonnet", "claude-sonnet-5-5:high", "claude/*"],
  // Globs over provider/id and over the bare id.
  ["claude/*"],
  ["*sonnet*"],
  ["*SONNET*:xhigh"],
  ["claude-sonnet-5-?"],
  ["gpt-6.2-sol-[m]ini"],
  ["gpt-6.2-sol-[!m]*", "gpt-6.2-sol-[^2]*"],
  ["{claude,codex}/*sonnet*", "codex/{gpt,shared}*"],
  ["{,primary}*:low"],
  ["MIXED_case*", "gateway/EU/*"],
  ["*:high"],
  ["*"],
  ["?"],
  // `*` and `?` never cross a slash; `**` does.
  ["gateway/*"],
  ["gateway/*/*"],
  ["gateway/**"],
  ["relay/*", "relay/eu/*:max"],
  ["zai/*", "*/glm-5"],
  ["claude-*-5-5-20*"],
  // An invalid level stays part of the glob.
  ["*sonnet*:bogus"],
  // Ids with glob characters resolve exactly first.
  ["bracketed-model[1m]", "bracketed-model[1m]:high"],
  ["shared-id*"],
  // An unclosed class is a literal bracket, and a reversed range matches
  // nothing.
  ["bracketed-model[1m*", "[a", "[z-a]*"],
  // A leading ! negates, and a leading # is a comment.
  ["!*sonnet*"],
  ["!claude/*"],
  ["#claude*"],
  // Braces without a comma, and a brace without its partner, are text.
  ["{}*"],
  ["*{}*"],
  ["{claude}/*"],
  ["tagged{beta}*", "*{beta}"],
  ["tagged{beta*", "*beta}"],
  ["{claude,{}}/*sonnet*", "{relay{,/eu}}/*"],
  ["[{}]*", "{gateway,relay}[/]*"],
];

const name = (found) => `${found.provider}/${found.id}`;
const cases = scopes.map((patterns) => {
  const { scopedModels, diagnostics } = resolveModelScopeFromModels(patterns, models);
  return {
    patterns,
    scoped: scopedModels.map((scoped) => ({ model: name(scoped.model), thinking: scoped.thinkingLevel ?? null })),
    diagnostics: diagnostics.map(({ type, message }) => ({ type, message })),
  };
});

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const version = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).version;
const matcher = JSON.parse(readFileSync(join(root, "node_modules/minimatch/package.json"), "utf8")).version;
console.log(JSON.stringify({
  generator: "model-scope.mjs",
  source: { version, file: "dist/core/model-resolver.js", sha256: sha256(source), minimatch: matcher },
  node: process.version,
  models: models.map(({ provider, id, name, reasoning }) => ({ provider, id, name, reasoning })),
  scopes: cases,
}, null, 1));
