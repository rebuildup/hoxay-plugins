import { describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { pngSize } from "../../scripts/png-size.ts";

/**
 * Scoped check for docs/contracts/readme-visual-v1.md (#520).
 *
 * For the repository root README and every plugin README this asserts:
 *  - at least one embedded SVG figure with descriptive alt text;
 *  - every referenced image asset exists and lives under
 *    docs/readme-assets/ (never inside plugins/<name>/);
 *  - referenced SVGs are self-contained: no scripts, no external
 *    resource references, no foreignObject, no <image> embeds;
 *  - no Mermaid fences in scoped READMEs.
 *
 * Pure helpers are exported for the positive/negative fixture cases at
 * the bottom. No renderer or network access is required.
 */

const ROOT = path.resolve(import.meta.dir, "..", "..");

const IMAGE_RE = /!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g;
const MERMAID_RE = /```mermaid/;

/** Structural problems in one SVG source string. */
export function svgProblems(src: string): string[] {
  const problems: string[] = [];
  if (!/<svg[\s>]/.test(src)) problems.push("not an svg document");
  if (/<script[\s>]/i.test(src)) problems.push("contains <script>");
  if (/<foreignObject[\s>]/i.test(src)) problems.push("contains <foreignObject>");
  if (/<image[\s>]/i.test(src)) problems.push("contains <image> embed");
  if (/(?:href|xlink:href)\s*=\s*["']https?:/i.test(src))
    problems.push("references external resource");
  if (/url\(\s*["']?https?:/i.test(src)) problems.push("references external CSS url()");
  if (/@import\b/i.test(src)) problems.push("contains @import");
  if (!/<title[\s>]/.test(src) && !/aria-label=/.test(src))
    problems.push("missing accessible name (<title> or aria-label)");
  return problems;
}

interface ReadmeImage {
  alt: string;
  src: string;
}

function readmeImages(readme: string): ReadmeImage[] {
  const out: ReadmeImage[] = [];
  for (const m of readme.matchAll(IMAGE_RE)) {
    out.push({ alt: m[1] ?? "", src: m[2] ?? "" });
  }
  return out;
}

/** Problems for one README's image embeds, given a resolver for src → absolute path. */
export function readmeImageProblems(
  readmePath: string,
  readme: string,
  exists: (abs: string) => boolean = (abs) => existsSync(abs),
): string[] {
  const problems: string[] = [];
  const dir = path.dirname(readmePath);
  const images = readmeImages(readme);
  if (images.length === 0) problems.push("no embedded images");
  const svgCount = images.filter((i) => /\.svg(\?|#|$)/i.test(i.src)).length;
  if (svgCount === 0) problems.push("no embedded SVG figure");
  if (MERMAID_RE.test(readme)) problems.push("contains mermaid fence");
  for (const img of images) {
    if (!img.alt.trim()) problems.push(`image ${img.src} has empty alt text`);
    const abs = path.resolve(dir, img.src);
    if (!exists(abs)) {
      problems.push(`missing asset ${img.src}`);
      continue;
    }
    if (!abs.startsWith(path.join(ROOT, "docs", "readme-assets") + path.sep))
      problems.push(`asset ${img.src} outside docs/readme-assets/`);
    if (/\.svg(\?|#|$)/i.test(img.src)) {
      for (const p of svgProblems(readFileSync(abs, "utf8"))) problems.push(`svg ${img.src}: ${p}`);
    }
  }
  return problems;
}

function scopedReadmes(): string[] {
  const out = [path.join(ROOT, "README.md")];
  const pluginsDir = path.join(ROOT, "plugins");
  for (const name of readdirSync(pluginsDir)) {
    const p = path.join(pluginsDir, name, "README.md");
    if (existsSync(p)) out.push(p);
  }
  return out.sort();
}

describe("readme-visual-v1 scoped check", () => {
  test("every scoped README embeds a compliant SVG figure", () => {
    const failures: string[] = [];
    for (const readme of scopedReadmes()) {
      const problems = readmeImageProblems(readme, readFileSync(readme, "utf8"));
      for (const p of problems) failures.push(`${path.relative(ROOT, readme)}: ${p}`);
    }
    expect(failures).toEqual([]);
  });

  test("rendered evidence manifest is bound to final inputs", () => {
    // docs/contracts/readme-visual-v1.md: a stale capture is not proof.
    // The manifest records sha256 of every README + referenced asset at
    // capture time; --verify fails on any drift (offline, no Chrome).
    const manifest = path.join(ROOT, "docs", "readme-assets", "rendered", "manifest.json");
    expect(existsSync(manifest)).toBe(true);
    const res = Bun.spawnSync(["bun", "scripts/capture-readme_evidence.ts", "--verify"], {
      cwd: ROOT,
    });
    expect(res.exitCode).toBe(0);
  });
});

describe("readme-visual-v1 fixtures", () => {
  const GOOD_SVG = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><title>t</title><rect width="10" height="10"/></svg>`;
  const GOOD_README = `# x\n\n![A diagram](../../docs/readme-assets/x/a.svg)\n\n\`\`\`bash\nrun it\n\`\`\`\n`;

  test("positive: compliant SVG source has no problems", () => {
    expect(svgProblems(GOOD_SVG)).toEqual([]);
    // a real committed asset resolves cleanly end-to-end
    const real = path.join(ROOT, "plugins", "inbox", "README.md");
    expect(readmeImageProblems(real, readFileSync(real, "utf8"))).toEqual([]);
  });

  test("negative: mermaid fence flagged", () => {
    const bad = `${GOOD_README}\n\`\`\`mermaid\ngraph TD; A-->B\n\`\`\`\n`;
    expect(readmeImageProblems("/repo/README.md", bad)).toContain("contains mermaid fence");
  });

  test("negative: missing asset flagged", () => {
    const problems = readmeImageProblems("/repo/README.md", GOOD_README, () => false);
    expect(problems).toContain("missing asset ../../docs/readme-assets/x/a.svg");
  });

  test("negative: SVG with script/external image flagged", () => {
    expect(svgProblems(`<svg><script>alert(1)</script></svg>`)).toContain("contains <script>");
    expect(svgProblems(`<svg><image href="https://evil.example/x.png"/></svg>`)).toEqual(
      expect.arrayContaining(["contains <image> embed", "references external resource"]),
    );
    expect(svgProblems(`<svg><rect width="1" height="1"/></svg>`)).toContain(
      "missing accessible name (<title> or aria-label)",
    );
  });

  test("negative: truncated PNG capture is rejected", () => {
    // --verify must not trust a surviving IHDR header: a capture cut off
    // mid-stream still reports dimensions but cannot be rendered.
    const real = path.join(ROOT, "docs", "readme-assets", "rendered", "root", "800.png");
    const dir = mkdtempSync(path.join(tmpdir(), "png-size-"));
    const truncated = path.join(dir, "truncated.png");
    writeFileSync(truncated, readFileSync(real).subarray(0, 24));
    expect(pngSize(truncated)).toBeNull();
    expect(pngSize(real)).not.toBeNull();
  });
});
