// Regenerates reference-model-resolution.json from an installed upstream 1.8 coding agent package:
//   HOME="$(mktemp -d)" LANG=en_US.UTF-8 \
//     node reference-model-resolution.mjs <coding agent directory> > reference-model-resolution.json
// The catalog is synthetic, every provider counts as authenticated (Quip has
// no unusable models), and nothing reads the agent's configuration or a network.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

for (const name of Object.keys(process.env)) if (name.endsWith("_CODING_AGENT_DIR")) delete process.env[name];
const root = process.argv[2];
// The agent package's name, with the first word of its name written as `<name>`.
const [scope, agentBase] = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).name.split("/");
const agentPackage = `${scope}/<name>-${agentBase.slice(agentBase.indexOf("-") + 1)}`;
const source = join(root, "dist/core/model-resolver.js");
const { resolveCliModel, resolveModelReference } = await import(pathToFileURL(source).href);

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
  // The longer provider first, so the longest-prefix rule decides.
  model("relay/eu", "model-z"),
  model("relay", "model-z"),
];

const cli = [
  [undefined, "qwen4-abliterated"],
  [undefined, "QWEN4-ABLITERATED"],
  [undefined, "  primary  "],
  [undefined, "qwen4-standard"],
  ["llama.cpp", "qwen4-standard"],
  ["LLAMA.CPP", "qwen4-standard"],
  ["omlx", "standard"],
  [undefined, "llama.cpp/qwen4-standard"],
  [undefined, "omlx/qwen4-standard"],
  [undefined, "OMLX / qwen4-standard"],
  [undefined, "omlx/standard"],
  [undefined, "omlx/"],
  [undefined, "opus"],
  [undefined, "sonnet"],
  [undefined, "claude-sonnet"],
  [undefined, "haiku"],
  [undefined, "Claude Opus"],
  [undefined, "Qwen4 35B"],
  [undefined, "gpt"],
  [undefined, "sol"],
  [undefined, "standard"],
  [undefined, "shared-id"],
  [undefined, "shared"],
  ["codex", "shared-id"],
  [undefined, "claude/shared-id"],
  [undefined, "sonnet:high"],
  [undefined, "sonnet:HIGH"],
  [undefined, "sonnet:bogus"],
  [undefined, "sonnet:"],
  [undefined, "claude/sonnet:xhigh"],
  [undefined, "claude/sonnet:minimal"],
  ["claude", "opus:max"],
  ["claude", "claude/opus"],
  [undefined, "primary:off"],
  [undefined, "alternate:high"],
  [undefined, "zai/glm-5"],
  [undefined, "zai/glm-5:low"],
  [undefined, "bracketed-model[1m]"],
  [undefined, "model:with:colons"],
  [undefined, "model:with:colons:medium"],
  [undefined, "deepseek-v4-pro:high"],
  [undefined, "deepseek-v4-pro:high:low"],
  [undefined, "deepseek-v4-pro"],
  [undefined, "mixed_case-model"],
  [undefined, "gateway/model-x"],
  [undefined, "gateway/eu/model-x"],
  [undefined, "GATEWAY/EU/model-y:high"],
  [undefined, "model-x"],
  [undefined, "model-y"],
  [undefined, "relay/eu/model-z"],
  [undefined, "relay/model-z"],
  [undefined, "relay/eu/z"],
  [undefined, "claude/nosuch"],
  [undefined, "claude/nosuch:high"],
  ["claude", "nosuch"],
  ["nosuch", "opus"],
  ["claude", undefined],
  [undefined, "nosuch"],
  [undefined, "nosuch:high"],
  [undefined, ""],
  [undefined, "   "],
  [undefined, ":high"],
];

const modelRuntime = (catalog) => ({ getModels: () => catalog, hasConfiguredAuth: () => true });
const name = (found) => (found ? `${found.provider}/${found.id}` : null);
const cliCases = [];
for (const [provider, text] of cli) {
  for (const thinking of [undefined, "high"]) {
    const result = resolveCliModel({ cliProvider: provider, cliModel: text, cliThinking: thinking, modelRuntime: modelRuntime(models) });
    cliCases.push({
      provider: provider ?? null,
      model: text ?? null,
      thinking: thinking ?? null,
      resolved: name(result.model),
      thinking_level: result.thinkingLevel ?? null,
      warning: result.warning ?? null,
      error: result.error ?? null,
    });
  }
}
const empty = resolveCliModel({ cliModel: "anything", modelRuntime: modelRuntime([]) });
cliCases.push({ provider: null, model: "anything", thinking: null, empty_catalog: true, resolved: null, thinking_level: null, warning: null, error: empty.error });

// The general reference resolver with each suffix rule, for --models later.
const references = [];
for (const text of ["sonnet", "sonnet:high", "sonnet:bogus", "sonnet:bogus:high", "sonnet:high:bogus", "claude/haiku:low", "shared-id", "shared", "qwen4-standard:medium", "deepseek-v4-pro:high", "nosuch:high", "omlx/qwen4-standard:nope", "gpt:max", ""]) {
  for (const thinkingSuffix of ["none", "lenient", "strict"]) {
    for (const fuzzy of [false, true]) {
      const result = resolveModelReference({ text, thinkingSuffix, fuzzy }, models, () => true);
      references.push({
        text, suffix: thinkingSuffix, fuzzy,
        status: result.status,
        resolved: result.status === "resolved" ? name(result.model) : null,
        candidates: result.status === "ambiguous" ? result.candidates.map(name) : [],
        thinking_level: result.thinkingLevel ?? null,
        warning: result.warning ?? null,
      });
    }
  }
}

// localeCompare orders ids and providers in several places.
const collation = [
  "a", "A", "b", "B", "ab", "aB", "Ab", "aab", "aAb", "a b", "a_b", "a-b", "a-B", "A-b", "a,b", "a;b", "a:b", "a!b",
  "a?b", "a.b", "a'b", "a\"b", "a(b", "a)b", "a[b", "a]b", "a{b", "a}b", "a@b", "a*b", "a/b", "a\\b", "a&b", "a#b",
  "a%b", "a`b", "a^b", "a+b", "a<b", "a=b", "a>b", "a|b", "a~b", "a$b", "a0b", "a9b", "a1", "a10", "a2", "a\u0001b",
  // ICU weights tab, line feed, vertical tab, form feed, carriage return and
  // next line as whitespace before the space, and ignores other controls.
  "a\tb", "a\nb", "a\u000bb", "a\fb", "a\rb", "a\u0085b", "a\u001fb", "a\u007fb", "a\u009fb", "\tab", "ab\n",
  "gpt-6.2-sol", "gpt-6.2-sol-mini", "gpt-6.2-sol-20261101", "claude-sonnet-5-5", "claude-sonnet-5-5-20261001",
  "Mixed_Case-Model", "mixed-case-model", "MIXED_CASE_MODEL", "zai/glm-5", "qwen4-abliterated", "qwen4-standard", "",
  "oMLX", "OpenAI-compatible", "llama.cpp", "claude", "codex", "gateway", "gateway/eu",
];
const sorted = [...collation].sort((a, b) => a.localeCompare(b));
const comparisons = [];
for (const a of collation) for (const b of collation) comparisons.push(Math.sign(a.localeCompare(b)));

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const version = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).version;
console.log(JSON.stringify({
  generator: "reference-model-resolution.mjs",
  source: { package: agentPackage, version, file: "dist/core/model-resolver.js", sha256: sha256(source) },
  node: process.version,
  icu: process.versions.icu,
  collator_locale: Intl.Collator().resolvedOptions().locale,
  models: models.map(({ provider, id, name, reasoning }) => ({ provider, id, name, reasoning })),
  cli: cliCases,
  references,
  collation: { strings: collation, sorted, comparisons },
}, null, 1));
