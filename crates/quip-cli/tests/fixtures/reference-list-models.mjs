// Regenerates reference-list-models.json from an installed upstream 1.8 coding agent package:
//   HOME="$(mktemp -d)" LANG=en_US.UTF-8 \
//     node reference-list-models.mjs <coding agent directory> > reference-list-models.json
// The catalogs are synthetic and every model counts as available, so nothing
// reads the agent's configuration, credentials or a network. The upstream
// listModels prints each table; console.log is captured as it would format it.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { format } from "node:util";

for (const name of Object.keys(process.env)) if (name.endsWith("_CODING_AGENT_DIR")) delete process.env[name];
const root = process.argv[2];
// The agent package's name, with the first word of its name written as `<name>`.
const [scope, agentBase] = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).name.split("/");
const agentPackage = `${scope}/<name>-${agentBase.slice(agentBase.indexOf("-") + 1)}`;
const source = join(root, "dist/cli/list-models.js");
const { listModels } = await import(pathToFileURL(source).href);

const model = (provider, id, contextWindow, maxTokens, reasoning = true, images = true) => ({
  provider, id, name: id, contextWindow, maxTokens, reasoning, input: images ? ["text", "image"] : ["text"],
});
const catalog = [
  model("oMLX", "qwen4-standard", 1_048_576, 32_768),
  model("oMLX", "qwen4-abliterated", 1_048_576, 32_768),
  model("llama.cpp", "qwen4-standard", 32_768, 4_096),
  model("OpenAI-compatible", "primary", 262_144, 32_768),
  model("OpenAI-compatible", "alternate", 200_000, 25_000, false, false),
  model("OpenAI-compatible", "mixed-case-model", 999, 1_000),
  model("OpenAI-compatible", "Mixed_Case-Model", 1_000_000, 0, true, false),
  model("OpenAI-compatible", "zai/glm-5", 2_250, 2_050),
  model("OpenAI-compatible", "qwen-λ-модель", 2_150, 65_536),
  model("OpenAI-compatible", "emoji-😀-model", 999_950, 999_999),
  model("claude", "claude-opus-5-5", 1_000_000, 128_000),
  model("claude", "shared-id", 1_250_000, 64_000, true, false),
  model("codex", "shared-id", 400_000, 128_000),
  model("codex", "gpt-6.2-sol", 2_000_000, 1_048_576, false, true),
  model("gateway/eu", "model-x", 12_345_678, 7),
  model("gateway", "model-x", 1_500, 1_001),
];
const cases = [
  ["every model", catalog, undefined],
  ["an empty search lists every model", catalog, ""],
  ["one token", catalog, "qwen"],
  ["two tokens", catalog, "omlx standard"],
  ["a provider and an id", catalog, "claude/opus"],
  ["a provider", catalog, "OpenAI"],
  ["a nested provider", catalog, "gateway"],
  ["non-ASCII", catalog, "модель"],
  ["no match", catalog, "nosuch"],
  ["no match with quotes", catalog, "say \"hi\""],
  ["short names keep the header widths", [model("p", "m", 5, 5, false, false)], undefined],
  ["no models", [], undefined],
  ["no models and a search", [], "qwen"],
];

const output = async (models, search) => {
  const lines = [];
  const log = console.log;
  console.log = (...args) => lines.push(format(...args));
  try {
    await listModels({ getAvailable: async () => models }, search, AbortSignal.timeout(15_000));
  } finally {
    console.log = log;
  }
  // The upstream login help names its installed documentation; the package
  // directory is not recorded.
  return lines.map((line) => `${line.replaceAll(root, "<agent>")}\n`).join("");
};

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const version = JSON.parse(readFileSync(join(root, "package.json"), "utf8")).version;
const results = [];
for (const [name, models, search] of cases) {
  results.push({
    name,
    search: search ?? null,
    models: models.map(({ provider, id, contextWindow, maxTokens, reasoning, input }) => ({
      provider, id, context: contextWindow, max_out: maxTokens, reasoning, images: input.includes("image"),
    })),
    output: await output(models, search),
  });
}
console.log(JSON.stringify({
  generator: "reference-list-models.mjs",
  source: { package: agentPackage, version, file: "dist/cli/list-models.js", sha256: sha256(source) },
  node: process.version,
  icu: process.versions.icu,
  cases: results,
}, null, 2));
