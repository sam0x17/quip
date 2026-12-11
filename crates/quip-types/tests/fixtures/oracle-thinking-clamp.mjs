// Regenerates oracle-thinking-clamp.json from an installed Pi 1.8 package:
//   HOME="$(mktemp -d)" node oracle-thinking-clamp.mjs <pi-coding-agent directory> > oracle-thinking-clamp.json
// Each case is a synthetic model offering a subset of Pi's seven levels, which
// covers every subset of Quip's (off, low, high, xhigh) and of an external
// model's efforts; the other levels are disabled through `thinkingLevelMap`.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[2];
const ai = join(root, "node_modules/@earendil-works/pi-ai");
const source = join(ai, "dist/models.js");
const { clampThinkingLevel, getSupportedThinkingLevels } = await import(pathToFileURL(source).href);

const pi = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const cases = [];
for (let mask = 0; mask < 1 << pi.length; mask++) {
  const levels = pi.filter((_, index) => mask & (1 << index));
  const thinkingLevelMap = Object.fromEntries(pi.map((level) => [level, levels.includes(level) ? level : null]));
  const model = { id: "synthetic", provider: "synthetic", reasoning: true, thinkingLevelMap };
  const supported = getSupportedThinkingLevels(model);
  if (JSON.stringify(supported) !== JSON.stringify(levels)) {
    throw new Error(`levels ${levels} were offered as ${supported}`);
  }
  for (const requested of pi) {
    cases.push({ levels, requested, clamped: clampThinkingLevel(model, requested) });
  }
}
// A model without reasoning offers only "off" in Pi; Quip lists no levels for it.
for (const requested of pi) {
  const model = { id: "plain", provider: "synthetic", reasoning: false };
  cases.push({ levels: [], reasoning: false, requested, clamped: clampThinkingLevel(model, requested) });
}

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
const version = JSON.parse(readFileSync(join(ai, "package.json"), "utf8")).version;
console.log(JSON.stringify({
  generator: "oracle-thinking-clamp.mjs",
  source: { package: "@earendil-works/pi-ai", version, file: "dist/models.js", sha256: sha256(source) },
  node: process.version,
  cases,
}, null, 1));
