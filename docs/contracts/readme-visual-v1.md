# README visual presentation contract v1

Status: normative project-local contract. Scope: repository root README and every public plugin README. Product behavior remains governed by the corresponding public contracts and implementation. This contract governs how that behavior is communicated; it does not expand capabilities.

## Purpose and hierarchy

A first-time user must understand the problem solved, the changed workflow and how to start using it before reading implementation internals. The root README introduces the whole product and routes to individual plugins; plugin READMEs explain concrete outcomes and entry points. Detailed API schemas, raw traces, full command output and audit evidence belong in contracts/research or linked files, not the main visual narrative. Keep executable setup commands concise and selectable when they are actually needed.

## Required representation

- Structure, relationships, workflow changes and lifecycle are presented as deliberately composed **standalone SVG assets** committed to Git and embedded as ordinary README images with descriptive alt text. They must render without Mermaid, JavaScript, network fonts, external images or renderer-specific runtime dependencies. Mermaid/Graphviz code blocks, ASCII diagrams, auto-layout node exports and images of source code or raw JSON are not accepted substitutes for these explanatory diagrams. SVG is the delivery format, not an excuse to generate a generic box-and-arrow layout.
- Design the information and its spatial hierarchy first, not a script or diagram DSL that mechanically maps the specification headings or data fields into boxes. Compose explicit positions, alignment, grouping, connector routing, typography and whitespace in SVG. Optional build tooling may validate or faithfully export an already designed artifact; no new generic diagram-generation pipeline is required. Actual short commands and results can remain Markdown text; raw CLI records may be linked as technical evidence.
- Each diagram answers one concrete question. Use a stable grid, shared margins, readable text hierarchy, meaningful grouping and restrained consistent connector semantics. Reserve the largest visual area for the user-visible outcome; technical labels are subordinate. Do not use color alone to encode status or relationship. No redundant prose inside diagrams, disconnected decorations, arbitrary card grids, crossing/ambiguous edges, clipped text, or large dead regions. Avoid relying on tiny ID strings as the main message.
- Use actual product screenshots to show real operations and surrounding workspace context where that is material. Capture at a useful aspect ratio and crop only irrelevant area; do not stretch, redraw, or claim a fixture render is an actual operation. Mark Actual / Fixture / Model explicitly where ambiguity exists. A real binary producing fixture JSON is not proof of real harness continuation; a component story is not a live application workflow. No private workspace, secret, credential, or unrelated notification in assets. Follow repository isolation rules.
- README visual assets (SVG figures, captures, provenance notes) are committed under `docs/readme-assets/<plugin>/` — never inside `plugins/<name>/`. The binary-freshness gate treats any change under a plugin tree (other than `bin/`, the manifest, `README.md`, `package.json`) as payload source drift, so co-located assets would force needless native-binary rebuilds. The root README uses `docs/readme-assets/root/`.
- Keep the visible claims aligned with current contracts and proven behavior. Delivery/settle is distinct from session close and from a successful model turn; a stored execution observation is not liveness. Show capability limitations honestly. Avoid duplicate technical explanations across root and plugin README.

## Composition and content

For Sessions the primary question is: can the same work be continued when the harness or worker changes? Show before/after (native harness identity changes, logical session and intended context persist), then a compact real operation example and an explanatory structure/flow SVG. Show Router integration, storage/identity guarantees and install entry points only at the level needed by a new user; link the technical proofs. Use the actual current GUI state including supported mutations, not an obsolete read-only assumption. Do not conflate a manually recorded fixture with Router-driven transfer or claim all harnesses support native resume.

Apply the same purpose-first design discipline to all current public plugins and the root overview. Each plugin chooses its actual representative user task, appropriate visual media and spatial layout; the Sessions composition is not a mandatory page template. Reuse existing verified evidence when suitable; do not manufacture screenshots for CLI-only capabilities or force irrelevant UI. The root overview groups capabilities by user benefit, not only by internal package list.

## Acceptance and enforcement

1. Every required structural explanation is an embedded, self-contained SVG with a matching textual alternative; no Mermaid fences in scoped READMEs. Resolve relative links/assets and parse SVG. Reject unsupported external resource/script dependencies and missing assets/alt text. The scoped check is `tests/readme-visual.test.ts` (run by `bun run validate:fast`), which also carries positive/negative fixture cases; do not create a separate generic renderer or a heavy full-suite requirement.
2. Review actual rendered README and SVG at typical GitHub content width (about 800px) and a narrow view (about 375px), light and dark themes. Labels, grouping and reading order remain understandable without zoom; if detail cannot fit, split/simplify the figure. No clipping, overlaps, excess blank area or unreadable scaled text. Record actual captures for the changed representative surfaces, not merely SVG source inspection.
3. An independent image-capable reviewer, initially without implementation explanation, can state what the product enables and distinguish a changed workflow from a conceptual model. Then verify accuracy against Git contracts and real evidence. Correct visual and semantic blockers; source-only review and generated-file existence are insufficient.
4. Preserve evidence provenance and reproduction metadata in asset notes or research. Check numeric and text fidelity in any rendered CLI evidence; fix #518's missing numbers. Raw traces need not be embedded in the README.
5. Apply the current formally released aude-skills (design-refinement, system-quality, quality-gate, correctness-assurance) and relevant current design-skills (design-discipline, diagram-design, visual-review, composition-review). Resolve/update project-local skills via the repository lifecycle; record revision only as evidence. Do not hand-edit vendored skills.

## Sources

- [aude-skills: design-refinement](https://github.com/rebuildup/aude-skills/blob/main/skills/design-refinement/SKILL.md)
- [aude-skills: system-quality](https://github.com/rebuildup/aude-skills/blob/main/skills/system-quality/SKILL.md)
- [design-skills: design-discipline](https://github.com/rebuildup/design-skills/blob/main/skills/design-discipline/SKILL.md)
- [design-skills: diagram-design](https://github.com/rebuildup/design-skills/blob/main/skills/diagram-design/SKILL.md)
- [design-skills: visual-review](https://github.com/rebuildup/design-skills/blob/main/skills/visual-review/SKILL.md)
