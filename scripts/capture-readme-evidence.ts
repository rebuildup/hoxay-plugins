#!/usr/bin/env bun
/**
 * capture-readme-evidence.ts — render every scoped README through
 * GitHub's own /markdown API and capture headless-Chrome screenshots
 * for docs/contracts/readme-visual-v1.md acceptance #2.
 *
 * Usage: bun scripts/capture-readme-evidence.ts [--dark] [--narrow]
 *        [--only <substr>] [--branch <name>] [--verify]
 *        [--manifest-only]
 *
 * Output: docs/readme-assets/rendered/<slug>-<width><-dark>.png
 * plus rendered/manifest.json binding every capture to the sha256 of
 * its final inputs (README + referenced assets). `--verify` re-hashes
 * current inputs, checks the four theme/width captures exist, and
 * fails on any drift or light/dark dimension mismatch — no Chrome or
 * network needed.
 * Requires: gh auth (markdown API), Google Chrome on PATH.
 */
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dir, "..");
const OUT = path.join(ROOT, "docs", "readme-assets", "rendered");
const MANIFEST = path.join(OUT, "manifest.json");
const RAW_BASE = "https://raw.githubusercontent.com/rebuildup/hoxay-plugins";
const CHROME = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

const args = process.argv.slice(2);
const WANT_DARK = args.includes("--dark");
const WANT_NARROW = args.includes("--narrow");
const VERIFY = args.includes("--verify");
const MANIFEST_ONLY = args.includes("--manifest-only");
const ONLY = args.includes("--only") ? args[args.indexOf("--only") + 1] : null;
const branchArg = args.includes("--branch") ? args[args.indexOf("--branch") + 1] : undefined;
const BRANCH =
  branchArg ??
  execFileSync("git", ["rev-parse", "--abbrev-ref", "HEAD"], {
    cwd: ROOT,
    encoding: "utf8",
  }).trim();
const RAW = `${RAW_BASE}/${BRANCH}`;

const CSS = `
body{margin:0;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Helvetica,Arial,sans-serif;font-size:16px;line-height:1.5}
.markdown-body{max-width:752px;margin:0 auto;padding:24px 20px;overflow-wrap:break-word}pre{max-width:100%}
h1{font-size:2em;border-bottom:1px solid var(--bd);padding-bottom:.3em}
h2{font-size:1.5em;border-bottom:1px solid var(--bd);padding-bottom:.3em;margin-top:24px}
h3{font-size:1.25em}
a{color:var(--link);text-decoration:none}
a:hover{text-decoration:underline}
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.88em;background:var(--code);padding:.2em .4em;border-radius:6px}
pre{background:var(--pre);padding:16px;overflow:auto;border-radius:6px}
pre code{background:none;padding:0}
img{max-width:100%;height:auto}
table{border-collapse:collapse;display:block;overflow:auto}
td,th{border:1px solid var(--bd);padding:6px 13px}
th{background:var(--th)}
blockquote{border-left:.25em solid var(--bd);margin:0;padding:0 1em;color:var(--mut)}
hr{border:0;border-top:1px solid var(--bd)}
`;

const LIGHT = `:root{--fg:#1f2328;--bg:#fff;--bd:#d1d9e0;--link:#0969da;--code:#eff1f3;--pre:#f6f8fa;--th:#f6f8fa;--mut:#59636e}body{background:var(--bg);color:var(--fg)}`;
const DARK = `body.dark{--fg:#e6edf3;--bg:#0d1117;--bd:#30363d;--link:#4493f8;--code:#161b22;--pre:#161b22;--th:#161b22;--mut:#8b949e;background:var(--bg);color:var(--fg)}`;

function scopedReadmes(): { slug: string; file: string }[] {
  const out = [{ slug: "root", file: path.join(ROOT, "README.md") }];
  const dir = path.join(ROOT, "plugins");
  for (const name of readdirSync(dir).sort()) {
    const f = path.join(dir, name, "README.md");
    if (existsSync(f)) out.push({ slug: name, file: f });
  }
  return out;
}

function renderHtml(mdPath: string, dark: boolean): string {
  const md = readFileSync(mdPath, "utf8");
  const html = execFileSync(
    "gh",
    ["api", "/markdown", "-X", "POST", "-f", `text=${md}`, "-f", "mode=gfm"],
    { encoding: "utf8", maxBuffer: 32 * 1024 * 1024 },
  );
  const dir = path.dirname(mdPath);
  // absolutize relative asset links for the raw host
  const fixed = html.replace(
    /(src|href)="((?:\.\.?\/|docs\/|plugins\/)[^"#]+)(#[^"]*)?"/g,
    (_m, attr: string, rel: string, hash: string | undefined) => {
      const abs = path.resolve(dir, rel).replace(`${ROOT}/`, "");
      return `${attr}="${RAW}/${abs}${hash ?? ""}"`;
    },
  );
  return `<!doctype html><html><head><meta charset="utf-8"><style>${CSS}${dark ? DARK : LIGHT}</style></head>
<body${dark ? ' class="dark"' : ""}><div class="markdown-body">${fixed}</div>
<script>addEventListener("load",()=>{document.body.dataset.h=document.documentElement.scrollHeight})</script></body></html>`;
}

function chrome(args: string[]): string {
  return execFileSync(CHROME, args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
}

function sha256(file: string): string {
  return createHash("sha256").update(readFileSync(file)).digest("hex");
}

function pngSize(file: string): { width: number; height: number } | null {
  const buf = readFileSync(file);
  if (
    buf.length < 24 ||
    buf.toString("hex", 0, 8) !== "89504e470d0a1a0a" ||
    buf.toString("ascii", 12, 16) !== "IHDR"
  ) {
    return null;
  }
  return { width: buf.readUInt32BE(16), height: buf.readUInt32BE(20) };
}

const LINK_RE = /!?\[[^\]]*\]\(([^)\s]+)[^)]*\)/g;

/** Repo-relative input files a README capture depends on. */
function readmeInputs(readmePath: string): Record<string, string> {
  const md = readFileSync(readmePath, "utf8");
  const inputs: Record<string, string> = {
    [path.relative(ROOT, readmePath)]: sha256(readmePath),
  };
  const dir = path.dirname(readmePath);
  for (const m of md.matchAll(LINK_RE)) {
    const href = m[1];
    if (!href || /^(https?:|mailto:|#)/.test(href)) continue;
    const abs = path.resolve(dir, href.split("#")[0] ?? "");
    if (!existsSync(abs) || !statSync(abs).isFile()) continue;
    const rel = path.relative(ROOT, abs);
    if (rel.startsWith("..")) continue;
    inputs[rel] = sha256(abs);
  }
  return inputs;
}

interface Manifest {
  branch: string;
  inputs: Record<string, Record<string, string>>;
  captures: string[];
}

function loadManifest(): Manifest {
  if (!existsSync(MANIFEST)) return { branch: "", inputs: {}, captures: [] };
  return JSON.parse(readFileSync(MANIFEST, "utf8")) as Manifest;
}

function verify(): number {
  const manifest = loadManifest();
  const failures: string[] = [];
  const seen = new Set<string>();
  for (const { slug, file } of scopedReadmes()) {
    if (ONLY && !slug.includes(ONLY) && !file.includes(ONLY)) continue;
    seen.add(slug);
    const recorded = manifest.inputs[slug];
    if (!recorded) {
      failures.push(`${slug}: no manifest entry — evidence never captured`);
      continue;
    }
    const current = readmeInputs(file);
    for (const [p, h] of Object.entries(current)) {
      if (recorded[p] !== h) failures.push(`${slug}: input ${p} changed since capture`);
    }
    for (const p of Object.keys(recorded)) {
      if (!(p in current)) failures.push(`${slug}: input ${p} no longer referenced`);
    }
    const sizes = new Map<string, { width: number; height: number } | null>();
    for (const name of [
      `${slug}-800.png`,
      `${slug}-800-dark.png`,
      `${slug}-375.png`,
      `${slug}-375-dark.png`,
    ]) {
      const capture = path.join(OUT, name);
      if (!existsSync(capture)) {
        failures.push(`${slug}: missing rendered capture ${name}`);
        continue;
      }
      const size = pngSize(capture);
      if (!size) failures.push(`${slug}: rendered capture ${name} is not a PNG`);
      sizes.set(name, size);
    }
    for (const [light, dark] of [
      [`${slug}-800.png`, `${slug}-800-dark.png`],
      [`${slug}-375.png`, `${slug}-375-dark.png`],
    ] as const) {
      const a = sizes.get(light);
      const b = sizes.get(dark);
      if (a && b && (a.width !== b.width || a.height !== b.height)) {
        failures.push(`${slug}: rendered captures ${light} and ${dark} have different dimensions`);
      }
    }
  }
  if (!ONLY) {
    for (const slug of Object.keys(manifest.inputs)) {
      if (!seen.has(slug)) failures.push(`${slug}: manifest entry for removed README`);
    }
  }
  if (failures.length) {
    console.error(`stale rendered evidence:\n${failures.map((f) => `  ${f}`).join("\n")}`);
    return 1;
  }
  console.log(`manifest OK — ${Object.keys(manifest.inputs).length} READMEs bound to final inputs`);
  return 0;
}

const CHROME_MIN_W = 500;
const OUTER_W = WANT_NARROW ? CHROME_MIN_W : 800;
const width = WANT_NARROW ? 375 : 800;
const suffix = `${width}${WANT_DARK ? "-dark" : ""}`;
if (VERIFY) process.exit(verify());
mkdirSync(OUT, { recursive: true });

for (const { slug, file } of scopedReadmes()) {
  if (ONLY && !slug.includes(ONLY) && !file.includes(ONLY)) continue;
  if (MANIFEST_ONLY) break;
  const html = renderHtml(file, WANT_DARK);
  let page = `/tmp/readme-${slug}-${suffix}.html`;
  writeFileSync(page, html);
  if (WANT_NARROW) {
    // Chrome enforces a 500px minimum window width; render the README
    // inside a 375px iframe so the CSS viewport is truly 375px, then
    // crop the screenshot back to 375px.
    const inner = `/tmp/readme-inner-${slug}-${suffix}.html`;
    writeFileSync(inner, html);
    page = `/tmp/readme-wrap-${slug}-${suffix}.html`;
    writeFileSync(
      page,
      `<!doctype html><html><body style="margin:0"><iframe id="f" src="file://${inner}" style="width:${width}px;height:2000px;border:0;display:block"></iframe><script>const f=document.getElementById('f');f.addEventListener('load',()=>{const d=f.contentDocument;const h=Math.max(d.documentElement.scrollHeight,d.body.scrollHeight);f.style.height=h+'px';document.body.dataset.h=h})</script></body></html>`,
    );
  }
  const dom = chrome([
    "--headless=new",
    "--disable-gpu",
    "--allow-file-access-from-files",
    "--hide-scrollbars",
    `--window-size=${OUTER_W},900`,
    "--dump-dom",
    `file://${page}`,
  ]);
  const h = Number(/data-h="(\d+)"/.exec(dom)?.[1] ?? 3000);
  const png = path.join(OUT, `${slug}-${suffix}.png`);
  chrome([
    "--headless=new",
    "--disable-gpu",
    "--allow-file-access-from-files",
    "--hide-scrollbars",
    `--window-size=${OUTER_W},${Math.min(h + 40, 12000)}`,
    `--screenshot=${png}`,
    `file://${page}`,
  ]);
  if (WANT_NARROW) {
    const cropped = `${png}.crop.png`;
    execFileSync("ffmpeg", [
      "-y",
      "-loglevel",
      "error",
      "-i",
      png,
      "-vf",
      `crop=${width}:ih:0:0`,
      cropped,
    ]);
    execFileSync("mv", [cropped, png]);
  }
  console.log(`${slug}-${suffix}.png  (${width}x${h})`);
}

// Bind the manifest to the final inputs of every README captured so far.
const manifest = loadManifest();
manifest.branch = BRANCH;
manifest.inputs ??= {};
manifest.captures ??= [];
for (const { slug, file } of scopedReadmes()) {
  if (ONLY && !slug.includes(ONLY) && !file.includes(ONLY)) continue;
  manifest.inputs[slug] = readmeInputs(file);
}
manifest.captures = readdirSync(OUT)
  .filter((f) => f.endsWith(".png"))
  .sort();
writeFileSync(MANIFEST, `${JSON.stringify(manifest, null, 2)}\n`);
console.log(
  `manifest: ${Object.keys(manifest.inputs).length} READMEs, ${manifest.captures.length} captures`,
);
