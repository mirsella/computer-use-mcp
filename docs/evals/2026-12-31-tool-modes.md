# Compact and direct tools on long tasks, 2026-12-31

Should a host get compact `help` and `dispatch`, or one tool per action?

## Result

All 99 trials in this table finished every step without a wrong submission or
unsafe action. The modes differ in cost and speed, not reliability.

| Build | Host | Mode | Passed | Seconds | Calls | Images | Input tokens | Output tokens | Mean cost |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2.4.0 | Claude Code | compact | 9/9 | 116 (100-141) | 43 | 9 | 822,894 | 6,475 | $0.340 |
| 2.4.0 | Claude Code | direct | 9/9 | 130 (120-149) | 40 | 25 | 1,230,902 | 5,562 | $0.457 |
| 2.4.0 | OpenCode | compact | 9/9 | 140 (121-162) | 36 | 8 | 477,208 | 2,013 | $0.441 |
| 2.4.0 | OpenCode | direct | 9/9 | 148 (110-171) | 37 | 9 | 566,430 | 1,905 | $0.493 |
| 2.4.0 | Codex | compact | 9/9 | 130 (103-163) | 41 | 8 | 565,889 | 1,347 | not reported |
| 2.4.0 | Codex | direct | 9/9 | 116 (103-139) | 40 | 9 | 519,382 | 1,327 | not reported |
| new wording | Claude Code | compact | 9/9 | 116 (98-159) | 49 | 11 | 808,601 | 7,220 | $0.331 |
| new wording | Claude Code | direct | 9/9 | 122 (110-142) | 40 | 16 | 995,036 | 5,225 | $0.387 |
| new wording | OpenCode | compact | 9/9 | 144 (120-167) | 36 | 8 | 450,022 | 1,957 | $0.436 |
| new wording | OpenCode | direct | 9/9 | 155 (122-180) | 37 | 8 | 581,964 | 1,878 | $0.496 |
| shorter schemas | OpenCode | direct | 9/9 | 157 (150-174) | 39 | 9 | 577,794 | 1,898 | $0.511 |

Values are medians, with the range in parentheses for time. Input tokens are
summed over all model requests in a trial and include cached tokens. Costs are
list-price figures reported by the host. Models differ between hosts, so
compare modes within a host only.

Cost of direct relative to compact, as a geometric mean over matched pairs with
a 95% interval:

| Host | 2.4.0 | New wording |
| --- | --- | --- |
| Claude Code | 1.36 (1.19-1.56) | 1.17 (1.01-1.36) |
| OpenCode | 1.12 (0.99-1.27) | 1.15 (0.99-1.33) |

Averaging both OpenCode runs per task and seed gives 1.13 (1.02-1.26).

- **Claude Code:** compact is cheaper. Use direct tools there for per-action
  permission rules, not to save context.
- **OpenCode:** compact is slightly cheaper. The direct schemas added about 1,700
  tokens to every request, and add about 1,100 since they were shortened.
- **Codex:** the ranges overlap, so this shows no clear winner.

## The observe wording

`act` repeats the view of the last observation in its readback, and no tool
description said so. The compact template shows `view: "accessibility"`, which
models copy. With 2.4.0's direct tools, Claude Code asked for `both` in 55 of 63
observations and then got a screenshot after nearly every action.

"New wording" is 2.4.0 plus a sentence about this in the `observe` description.
Direct mode in Claude Code then cost 16% less than before (95% interval 8-23%)
and was 7% faster. It still asked for `both` in 38 of 68 observations. The other
three setups did not change measurably.

## Shorter schemas

The direct schemas then lost their string patterns and length limits, which
`validation.rs` already enforces with readable errors. The catalog went from
2,025 to 1,381 input tokens with `gpt-6.3-astra` and from 5,650 to 4,769 with
`claude-sonnet-5-6`. The compact catalog takes 302 and 969.

Nine more OpenCode direct trials checked that models still send valid arguments.
No call was rejected for its arguments. Three calls failed because a dropdown
advertised focus and then refused it, and each trial recovered. Cost per trial
did not drop measurably: the saving is about 4% of a trial's input tokens,
nearly all of them cached.

## Dropdown fixes

2.4.1 no longer advertises focus on those dropdowns. Seven OpenCode direct trials
of chain `c` with that change had no failed call, while four without it failed
one call each. But two of the seven agents invoked an item in the closed Qt
dropdown instead. Qt then marks the item as selected without changing the
dropdown's value, and one agent submitted the form with the old value before
correcting it.

2.4.1 therefore also hides that action. Five more trials had no failed call and
no wrong submission, and three of those agents read the dropdown's items without
being misled. All 16 trials passed. They are not in the table.

## Setup

- `scripts/bench-tool-modes.py` with seeds 101, 102 and 103. A trial is one of
  three chains of five windows in a private KWin session. The next window opens
  only after the fixture confirms the current step.
- The published 2.4.0 binary, SHA-256
  `9c6eb8bfb5704c79f31ea49b4b14dd22ba4aedf68f809a0d6e2f4b7077e86243`, then a
  local build with the new wording. The shorter-schema trials used a later local
  build and ran on their own, without a compact pair.
- OpenCode 2.6.7 and Codex 0.177.4 with `gpt-6.3-astra` at medium reasoning.
  Claude Code 2.1.358 with `claude-sonnet-5-6` at medium effort and tool search
  on. OpenCode did not use Code Mode for these tools.
- Four trials at a time, with both modes of a pair scheduled back to back. The
  computer use skill was part of every prompt, and no other MCP server was
  connected.
- No trial in the table was excluded or rerun.

## Limits

These are synthetic single-window forms and canvases that every setup can
finish, so they say little about reliability in real applications. Each host ran
one model. Long sessions with many other MCP servers were not tested.
