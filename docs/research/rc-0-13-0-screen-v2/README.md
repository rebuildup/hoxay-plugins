# rc-0-13-0 TUI screen captures (tui-surfaces/v2)

Live `herdr pane read` text captures of every plugin TUI entrypoint,
taken in the isolated herdr session `rc298v`
(`/tmp/herdr-rc298v`, socket
`xdg-config/herdr/sessions/rc298v/herdr.sock`) against the
`release-0-13-0` binaries after the tui-surfaces/v2 migration (#392
rollout, forge included via #463 / PR #464).

## File → surface map

| file | pane | surface |
|---|---|---|
| p2.txt | w1:p2 | artifacts — registry |
| p3.txt | w1:p3 | automations — tasks |
| p4.txt | w1:p4 | checkpoints — browser |
| p5.txt | w1:p5 | controls — agents |
| p6.txt | w1:p6 | conversations |
| p7.txt | w1:p7 | git — repository |
| p8.txt | w1:pJ | git — forge (v2 console; pane re-created after #463 payload update) |
| p9.txt | w1:p9 | handoff — records |
| pA.txt | w1:pA | inbox |
| pB.txt | w1:pB | machines — inventory |
| pC.txt | w1:pC | mcp — diagnostics |
| pD.txt | w1:pD | projects — registry |
| pE.txt | w1:pE | projects — scripts |
| pF.txt | w1:pF | secrets — bindings |
| pG.txt | w1:pG | textgen — generate |
| pH.txt | w1:pH | usage |

## Notes

- Captures are `pane read --source visible` plain-text screen dumps
  (40 rows), not images; they evidence the rendered v2 console
  (header chips, section/item rows, footer hints) rather than pixels.
- `p8.txt` was re-captured after the forge TUI v2 migration: the
  original pane (w1:p8) still ran the v1 binary image, so the tab was
  closed and the TUI relaunched as w1:pJ on the rebuilt payload.
- Honest empty/error states are expected where the fixture has no
  data or external CLIs are unavailable (e.g. forge `gh` resolution,
  machines inventory).
- These text captures complement — not replace — the reviewed JPEG
  evidence under `rc-0-13-0-screen/` (PR #391).
