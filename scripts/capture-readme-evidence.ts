#!/usr/bin/env bun
/**
 * capture-readme-evidence.ts — render every scoped README through
 * GitHub's own /markdown API and capture headless-Chrome screenshots
 * for docs/contracts/readme-visual-v1.md acceptance #2.
 *
 * Usage: bun scripts/capture-readme-evidence.ts [--dark] [--narrow]
 *        [--only <substr>]
 *
 * Output: docs/readme-assets/rendered/<slug>-<width><-dark>.png
 * Requires: gh auth (markdown API), Google Chrome on PATH.
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dir, "..");
const OUT = path.join(ROOT, "docs", "readme-assets", "rendered");
const BRANCH = "520";
const RAW = `https://raw.githubusercontent.com/rebuildup/hoxay-plugins/${BRANCH}`;
const CHROME = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

const args = process.argv.slice(2);
const WANT_DARK = args.includes("--dark");
const WANT_NARROW = args.includes("--narrow");
const ONLY = args.includes("--only") ? args[args.indexOf("--only") + 1] : null;

const CSS = `
body{margin:0;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Helvetica,Arial,sans-serif;font-size:16px;line-height:1.5}
.markdown-body{max-width:752px;margin:0 auto;padding:24px 20px;overflow-wrap:anywhere}.markdown-body code{overflow-wrap:anywhere}pre{max-width:100%}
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
      const abs = path.resolve(dir, rel).replace(ROOT + "/", "");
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

const CHROME_MIN_W = 500;
const OUTER_W = WANT_NARROW ? CHROME_MIN_W : 800;
const width = WANT_NARROW ? 375 : 800;
const suffix = `${width}${WANT_DARK ? "-dark" : ""}`;
mkdirSync(OUT, { recursive: true });

for (const { slug, file } of scopedReadmes()) {
  if (ONLY && !slug.includes(ONLY) && !file.includes(ONLY)) continue;
  const html = renderHtml(file, WANT_DARK);
  let page = `/tmp/readme-${slug}-${suffix}.html`;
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
      "-y", "-loglevel", "error", "-i", png,
      "-vf", `crop=${width}:ih:0:0`, cropped,
    ]);
    execFileSync("mv", [cropped, png]);
  }
  console.log(`${slug}-${suffix}.png  (${width}x${h})`);
}
