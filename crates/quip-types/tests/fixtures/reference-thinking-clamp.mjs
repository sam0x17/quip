// Regenerates reference-thinking-clamp.json from an installed upstream 1.8 coding agent package:
//   HOME="$(mktemp -d)" node reference-thinking-clamp.mjs <coding agent directory> > reference-thinking-clamp.json
// Each case is a synthetic model offering a subset of the seven upstream levels, which
// covers every subset of Quip's (off, low, high, xhigh) and of an external
// model's efforts; the other levels are disabled through `thinkingLevelMap`.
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
const ai = sibling("ai");
const source = join(ai, "dist/models.js");
const { clampThinkingLevel, getSupportedThinkingLevels } = await import(pathToFileURL(source).href);

const upstreamLevels = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const cases = [];
for (let mask = 0; mask < 1 << upstreamLevels.length; mask++) {
  const levels = upstreamLevels.filter((_, index) => mask & (1 << index));
  const thinkingLevelMap = Object.fromEntries(upstreamLevels.map((level) => [level, levels.includes(level) ? level : null]));
  const model = { id: "synthetic", provider: "synthetic", reasoning: true, thinkingLevelMap };
  const supported = getSupportedThinkingLevels(model);
  if (JSON.stringify(supported) !== JSON.stringify(levels)) {
    throw new Error(`levels ${levels} were offered as ${supported}`);
  }
  for (const requested of upstreamLevels) {
    cases.push({ levels, requested, clamped: clampThinkingLevel(model, requested) });
  }
}
// A model without reasoning offers only "off" upstream; Quip lists no levels for it.
for (const requested of upstreamLevels) {
  const model = { id: "plain", provider: "synthetic", reasoning: false };
  cases.push({ levels: [], reasoning: false, requested, clamped: clampThinkingLevel(model, requested) });
}

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const { name, version } = JSON.parse(readFileSync(join(ai, "package.json"), "utf8"));
console.log(JSON.stringify({
  generator: "reference-thinking-clamp.mjs",
  source: { package: neutral(name), version, file: "dist/models.js", sha256: sha256(source) },
  node: process.version,
  cases,
}, null, 1));
